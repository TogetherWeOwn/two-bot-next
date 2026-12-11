#!/usr/bin/env node
import { readFileSync } from "node:fs";
import { isDirectInvocation } from "./is-direct-invocation.mjs";

const STATES = new Set(["ready", "starting", "down"]);
export const READYZ_REQUIRED = ["process", "gateway", "database", "token_invalid"];
export const READYZ_PARKED = new Map([["gateway", new Set(["down", "starting"])]]);

const isComponentRow = (row) =>
  Array.isArray(row) && row.length === 2 && typeof row[0] === "string" && STATES.has(row[1]);

export function checkReadyz(code, report) {
  const components = report?.components;
  if (typeof report !== "object" || report === null || "error" in report ||
      !Array.isArray(components) || !components.every(isComponentRow)) {
    throw new Error("Missing bot readiness component breakdown");
  }
  const state = new Map(components);
  if (state.size !== components.length || !READYZ_REQUIRED.every((name) => state.has(name))) {
    throw new Error("Unexpected bot readiness status or components");
  }
  const notReady = [...state].filter(([, status]) => status !== "ready");
  if (code === "200" && notReady.length === 0) {
    return `all ${state.size} components ready`;
  }
  if (code === "503" && notReady.length > 0 &&
      notReady.every(([name, status]) => READYZ_PARKED.get(name)?.has(status))) {
    const summary = notReady.map(([name, status]) => `${name} ${status}`).join(", ");
    return `process ready, ${summary} (parked, not E2E approval)`;
  }
  throw new Error("Unexpected bot readiness status or components");
}

if (isDirectInvocation(process.argv[1], import.meta.url)) {
  try {
    console.log(checkReadyz(process.argv[2], JSON.parse(readFileSync(process.argv[3], "utf8"))));
  } catch {
    console.error("Readiness gate failed: expected the bot's component breakdown, never an ownership refusal");
    process.exitCode = 1;
  }
}
