import { DurableObject } from "cloudflare:workers";
import type { Container as ContainerSdk, ContainerStartConfigOptions, State } from "@cloudflare/containers";
import { boundRead, releaseUpstream } from "./internal-actions.ts";

type Start = Parameters<ContainerSdk["start"]>;
type StartPorts = Parameters<ContainerSdk["startAndWaitForPorts"]>;
type Proxy = Parameters<ContainerSdk["containerFetch"]>;
type Stop = Parameters<ContainerSdk["stop"]>;
export type ContainerTask = {
  id: string;
  callback: string;
  payload: string;
  type: "scheduled" | "delayed";
  time: number;
  delayInSeconds: number | null;
};

const STATE_KEY = "__CF_CONTAINER_STATE";
const INACTIVITY_MS = 30 * 60_000;
const BACKSTOP_MS = 3 * 60_000;
const INSTANCE_TIMEOUT_MS = 8_000;
const PORT_TIMEOUT_MS = 20_000;
const POLL_INTERVAL_MS = 300;
const SIGNALS = { SIGINT: 2, SIGTERM: 15, SIGKILL: 9 };
const NO_INSTANCE = "there is no container instance";
const CAPACITY_LIMITED = "too many containers per second";

function providerMessage(error: unknown): string {
  return error instanceof Error ? error.message.toLowerCase() : "";
}

function poll(ms: number, signal: AbortSignal): Promise<void> {
  return boundRead(new Promise<void>(resolve => setTimeout(resolve, ms)), signal);
}

/** The native lifecycle for the bot's existing Container binding. */
export abstract class BotContainerRuntime<Env> extends DurableObject<Env> {
  protected abstract defaultPort: number;
  protected abstract envVars: Record<string, string>;
  protected requiredPorts?: number[];
  protected abstract onStart(): Promise<void>;
  protected abstract onStop(): void;
  protected abstract onError(error: unknown): void;
  protected abstract runContainerTask(task: ContainerTask): Promise<void>;
  /** Restore scheduling for an already-running process after a backstop wake. */
  protected abstract recoverContainerAlarms(): Promise<void>;
  protected abstract configureContainer(container: NonNullable<DurableObjectState["container"]>): Promise<void>;
  private starting: Promise<void> | undefined;

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    // Keep SDK 0.3.7's persisted rows and state readable in both directions
    // so the current alarms carry over on deploy and on rollback.
    this.ctx.storage.sql.exec(`
      CREATE TABLE IF NOT EXISTS container_schedules (
        id TEXT PRIMARY KEY NOT NULL DEFAULT (randomblob(9)),
        callback TEXT NOT NULL,
        payload TEXT,
        type TEXT NOT NULL CHECK(type IN ('scheduled', 'delayed')),
        time INTEGER NOT NULL,
        delayInSeconds INTEGER,
        created_at INTEGER DEFAULT (unixepoch())
      )
    `);
  }

  private get runtime() {
    const container = this.ctx.container;
    if (!container) throw new Error("container binding unavailable");
    return container;
  }

  protected async retainRunningContainer(): Promise<void> {
    if (this.runtime.running) await this.runtime.setInactivityTimeout(INACTIVITY_MS);
  }

  async getState(): Promise<State> {
    return await this.ctx.storage.get<State>(STATE_KEY) ?? { status: "stopped", lastChange: Date.now() };
  }

  private setState(status: "running" | "healthy" | "stopped") {
    return this.ctx.storage.put(STATE_KEY, { status, lastChange: Date.now() });
  }

  private async launch(port: number, options: ContainerStartConfigOptions | undefined, signal: AbortSignal, wait: number): Promise<void> {
    if ((await this.getState()).status !== "stopped") {
      this.onStop();
      await this.setState("stopped");
    }
    const container = this.runtime;
    const config = {
      env: options?.envVars ?? this.envVars,
      enableInternet: options?.enableInternet ?? true,
      ...(options?.entrypoint ? { entrypoint: options.entrypoint } : {}),
      ...(options?.labels ? { labels: options.labels } : {}),
    };
    for (;;) {
      await this.configureContainer(container);
      signal.throwIfAborted();
      let requested = false;
      try {
        container.start(config);
        requested = true;
        await this.waitForPort(port, "containerstarthealthcheck", signal, wait);
        if (container.running) break;
      } catch (error) {
        const message = providerMessage(error);
        if (container.running || message.includes(CAPACITY_LIMITED) || (!requested && !message.includes(NO_INSTANCE))) throw error;
      }
      if (signal.aborted) throw new Error(NO_INSTANCE);
      await poll(wait, signal).catch(() => { throw new Error(NO_INSTANCE); });
    }
    await this.retainRunningContainer();
    await this.setState("running");
    await this.armNextAlarm();
  }

  private async waitForPort(port: number, path: string, signal: AbortSignal, wait: number): Promise<void> {
    const tcp = this.runtime.getTcpPort(port);
    for (;;) {
      signal.throwIfAborted();
      try {
        const probeSignal = AbortSignal.any([signal, AbortSignal.timeout(5_000)]);
        const request = tcp.fetch(`http://${path}`, { signal: probeSignal }).then(response => {
          if (probeSignal.aborted) releaseUpstream(response);
          return response;
        });
        const response = await boundRead(request, probeSignal);
        releaseUpstream(response);
        return;
      } catch (error) {
        signal.throwIfAborted();
        const message = providerMessage(error);
        if (!this.runtime.running || message.includes(CAPACITY_LIMITED) || message.includes(NO_INSTANCE)) throw error;
        if (path === "containerstarthealthcheck" && message.includes("the container is not listening")) return;
      }
      await poll(wait, signal);
    }
  }

  private async prepare(
    ports: number[], options: ContainerStartConfigOptions | undefined, signal: AbortSignal | undefined,
    instanceTimeout: number, portTimeout: number | undefined, wait: number,
  ): Promise<void> {
    const allocateSignal = AbortSignal.any([AbortSignal.timeout(instanceTimeout), ...(signal ? [signal] : [])]);
    allocateSignal.throwIfAborted();
    try {
      if (this.starting) {
        await boundRead(this.starting, allocateSignal).catch(() => allocateSignal.throwIfAborted());
      }
      if (!this.runtime.running) {
        if (this.starting) await boundRead(this.starting, allocateSignal);
        else {
          this.starting = this.launch(ports[0] ?? this.defaultPort, options, allocateSignal, wait)
            .finally(() => { this.starting = undefined; });
          await this.starting;
        }
      }
      if (portTimeout !== undefined) {
        const portSignal = AbortSignal.any([AbortSignal.timeout(portTimeout), ...(signal ? [signal] : [])]);
        for (const port of ports) await this.waitForPort(port, this.pingEndpoint, portSignal, wait);
        await this.setState("healthy");
      }
    } catch (error) {
      try { this.onError(error); }
      catch { /* The caller classifies this error without exposing provider text. */ }
      throw error;
    }
    await this.onStart();
  }

  protected readonly pingEndpoint: string = "health";

  async start(options?: Start[0], wait?: Start[1]): Promise<void> {
    const interval = wait?.waitInterval ?? POLL_INTERVAL_MS;
    await this.prepare([wait?.portToCheck ?? this.defaultPort], options, wait?.signal,
      wait?.retries === undefined ? INSTANCE_TIMEOUT_MS : wait.retries * interval, undefined, interval);
  }

  async startAndWaitForPorts(portsOrOptions?: StartPorts[0], cancellation?: StartPorts[1], start?: StartPorts[2]): Promise<void> {
    let ports = portsOrOptions;
    if (ports && typeof ports === "object" && !Array.isArray(ports)) {
      ({ ports, cancellationOptions: cancellation, startOptions: start } = ports);
    }
    await this.prepare(Array.isArray(ports) ? ports : ports === undefined ? this.requiredPorts ?? [this.defaultPort] : [ports],
      start, cancellation?.abort, cancellation?.instanceGetTimeoutMS ?? INSTANCE_TIMEOUT_MS,
      cancellation?.portReadyTimeoutMS ?? PORT_TIMEOUT_MS, cancellation?.waitInterval ?? POLL_INTERVAL_MS);
  }

  async containerFetch(input: Proxy[0], portOrInit?: Proxy[1], explicitPort?: Proxy[2]): Promise<Response> {
    const request = input instanceof Request ? input : new Request(input, typeof portOrInit === "object" ? portOrInit : undefined);
    const port = typeof portOrInit === "number" ? portOrInit : explicitPort ?? this.defaultPort;
    if (!this.runtime.running || (await this.getState()).status !== "healthy") {
      try {
        await this.startAndWaitForPorts(port, { abort: request.signal });
      } catch (error) {
        const message = providerMessage(error);
        if (message.includes(CAPACITY_LIMITED)) return new Response("Container capacity limited", { status: 429 });
        if (message.includes(NO_INSTANCE)) return new Response("Container instance unavailable", { status: 503 });
        return new Response("Container failed to start", { status: 500 });
      }
    }
    const url = new URL(request.url);
    url.protocol = "http:";
    return this.runtime.getTcpPort(port).fetch(url.href, request);
  }

  async stop(signal: Stop[0] = "SIGTERM"): Promise<void> {
    if (this.runtime.running) this.runtime.signal(typeof signal === "number" ? signal : SIGNALS[signal]);
  }

  async destroy(): Promise<void> {
    await this.runtime.destroy();
    this.onStop();
    // Native running is the shutdown receipt. A storage outage must not
    // turn a confirmed stop into an unconfirmed live process.
    await this.setState("stopped").catch(() => undefined);
  }

  async onActivityExpired(): Promise<void> {
    await this.stop();
  }

  async listSchedules<T>(name: string) {
    return [...this.ctx.storage.sql.exec<ContainerTask>(
      "SELECT * FROM container_schedules WHERE callback = ? ORDER BY time, id LIMIT 1", name,
    )].map(row => this.scheduleDetails<T>(row));
  }

  protected scheduleDetails<T>(row: ContainerTask) {
    let payload: T | undefined;
    try { payload = JSON.parse(row.payload); }
    catch { /* A malformed legacy payload cannot authorize work. */ }
    const { id: taskId, callback, time, type, delayInSeconds } = row;
    return { taskId, callback, time, type, payload, ...(type === "delayed" ? { delayInSeconds } : {}) };
  }

  async schedule<T>(when: number | Date, callback: string, payload: T, replace = false) {
    const delayed = typeof when === "number";
    const time = Math.floor(delayed ? Date.now() / 1000 + when : when.getTime() / 1000);
    const row = { id: crypto.randomUUID(), callback, time, type: delayed ? "delayed" : "scheduled",
      payload: JSON.stringify(payload) ?? "null", delayInSeconds: delayed ? when : null } satisfies ContainerTask;
    this.ctx.storage.sql.exec(
      "INSERT OR REPLACE INTO container_schedules (id, callback, time, type, payload, delayInSeconds) VALUES (?, ?, ?, ?, ?, ?)",
      row.id, row.callback, row.time, row.type, row.payload, row.delayInSeconds,
    );
    try {
      await this.armNextAlarm(replace ? row : undefined);
    } catch (error) {
      this.ctx.storage.sql.exec("DELETE FROM container_schedules WHERE id = ?", row.id);
      throw error;
    }
    if (replace) this.ctx.storage.sql.exec(
      "DELETE FROM container_schedules WHERE callback = ? AND id != ?", row.callback, row.id,
    );
    return this.scheduleDetails<T>(row);
  }

  deleteSchedules(callback: string): void {
    this.ctx.storage.sql.exec("DELETE FROM container_schedules WHERE callback = ?", callback);
  }

  private async armNextAlarm(replacement?: ContainerTask): Promise<void> {
    const [earliest] = [...this.ctx.storage.sql.exec<{ next: number | null }>(
      "SELECT MIN(time) AS next FROM container_schedules WHERE callback != ? OR id = ?",
      replacement?.callback ?? "", replacement?.id ?? "",
    )];
    const scheduled = earliest?.next == null ? Infinity : earliest.next * 1000;
    const backstop = this.ctx.container?.running ? Date.now() + BACKSTOP_MS : Infinity;
    const next = Math.min(scheduled, backstop);
    if (Number.isFinite(next)) await this.ctx.storage.setAlarm(next);
    else await this.ctx.storage.deleteAlarm();
  }

  override async alarm(info?: AlarmInvocationInfo): Promise<void> {
    try { await this.runDueTasks(); }
    catch (error) {
      if ((info?.retryCount ?? 0) < 3) throw error;
      // Preserve unfinished tasks beyond the platform's finite retry budget.
      await this.ctx.storage.setAlarm(Date.now() + 15_000);
    }
  }

  private async runDueTasks(): Promise<void> {
    // Fail closed on unfinished staging teardown before any keepalive can start.
    const due = [...this.ctx.storage.sql.exec<ContainerTask>(
      "SELECT * FROM container_schedules WHERE time <= ? ORDER BY callback = 'stagingExpiry' DESC, time, id",
      Math.floor(Date.now() / 1000),
    )];
    if (due.length === 0 && this.ctx.container?.running) {
      await this.recoverContainerAlarms().catch(() => {
        throw new Error("container alarm recovery failed");
      });
    }
    for (const task of due) {
      // A prior callback can delete other rows in the same alarm snapshot.
      if (!this.hasTask(task.id)) continue;
      try {
        await this.runContainerTask(task);
      } catch {
        console.warn(JSON.stringify({ event: "container_alarm_task_failed" }));
        // A callback that has replaced its row already has a successor.
        if (this.hasTask(task.id)) throw new Error("container alarm task failed");
      }
      this.ctx.storage.sql.exec("DELETE FROM container_schedules WHERE id = ?", task.id);
    }
    // Return the current alarm immediately. The next check is a durable alarm
    // and there is no long-lived monitor promise or JavaScript timer.
    await this.armNextAlarm();
  }

  private hasTask(id: string): boolean {
    const [task] = this.ctx.storage.sql.exec("SELECT id FROM container_schedules WHERE id = ?", id);
    return task !== undefined;
  }
}
