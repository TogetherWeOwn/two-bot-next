// Only the workerd superclass and native Container boundary are substituted.
export class DurableObject {
  constructor(ctx, env) {
    this.ctx = ctx;
    this.env = env;
    if (ctx?.container && !ctx.container.setInactivityTimeout) {
      ctx.container.setInactivityTimeout = async () => {};
    }
  }
}

export class WorkerEntrypoint extends DurableObject {}

// Module-scope bindings; tests opt in by assigning before importing a Worker.
export const env = new Proxy({}, { get: (_, name) => globalThis.__WORKER_ENV__?.[name] });

// The SDK pipes nonempty HTTP bodies through workerd's identity transform.
// Node's standard TransformStream has the same no-transform behavior.
globalThis.IdentityTransformStream = TransformStream;
