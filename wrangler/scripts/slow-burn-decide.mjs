#!/usr/bin/env node

import { closeSync, openSync, readSync } from "node:fs";
import { EMPTY_STATE, evaluateMetrics } from "../src/alert-rules.ts";
import { parseAlertScrape } from "../src/metrics-scrape.ts";

const MAX_CACHE_BYTES = 1024 * 1024;
const MAX_EXPOSITION_BYTES = 128 * 1024;

function usage() {
  console.error(
    "usage: slow-burn-decide.mjs --exposition <path> --ring <path> --now <epoch-seconds>",
  );
}

function argValue(args, name) {
  const index = args.indexOf(name);
  if (index === -1 || index + 1 >= args.length) return undefined;
  return args[index + 1];
}

function loadRing(path) {
  let raw;
  let fd;
  try {
    fd = openSync(path, "r");
    const buffer = Buffer.alloc(MAX_CACHE_BYTES + 1);
    let size = 0;
    while (size < buffer.length) {
      const count = readSync(fd, buffer, size, buffer.length - size, null);
      if (count === 0) break;
      size += count;
    }
    if (size > MAX_CACHE_BYTES) return [];
    raw = buffer.subarray(0, size).toString("utf8");
  } catch {
    return [];
  } finally {
    if (fd !== undefined) closeSync(fd);
  }
  let parsed;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return [];
  }
  if (!Array.isArray(parsed)) return [];
  const ring = [];
  for (const entry of parsed) {
    if (
      entry === null ||
      typeof entry !== "object" ||
      !Number.isFinite(entry.t) ||
      !Number.isSafeInteger(entry.received) ||
      !Number.isSafeInteger(entry.duplicate) ||
      !Number.isSafeInteger(entry.fastMoves) ||
      entry.received < 0 ||
      entry.duplicate < 0 ||
      entry.fastMoves < 0
    ) {
      return [];
    }
    ring.push({
      t: entry.t,
      received: entry.received,
      duplicate: entry.duplicate,
      fastMoves: entry.fastMoves,
    });
  }
  return ring;
}

function loadExposition(path) {
  let fd;
  try {
    fd = openSync(path, "r");
    const buffer = Buffer.alloc(MAX_EXPOSITION_BYTES + 1);
    let size = 0;
    while (size < buffer.length) {
      const count = readSync(fd, buffer, size, buffer.length - size, null);
      if (count === 0) break;
      size += count;
    }
    if (size > MAX_EXPOSITION_BYTES) return null;
    return buffer.subarray(0, size).toString("utf8");
  } finally {
    if (fd !== undefined) closeSync(fd);
  }
}

const args = process.argv.slice(2);
const expositionPath = argValue(args, "--exposition");
const ringPath = argValue(args, "--ring");
const nowRaw = argValue(args, "--now");
const now = nowRaw === undefined ? NaN : Number(nowRaw);
if (!expositionPath || !ringPath || !Number.isFinite(now)) {
  usage();
  process.exit(2);
}

const exposition = loadExposition(expositionPath);
const samples = exposition === null ? null : parseAlertScrape(exposition);
const ring = loadRing(ringPath);
const previous = { ...EMPTY_STATE, joinBurn: ring };
let verdict = { slow: false, fast: false, held: true, slowCovered: false, ring };
if (samples !== null) {
  const { firing, state, joinHeld, joinSlowCovered } = evaluateMetrics(samples, previous, now);
  verdict = {
    slow: firing.includes("voice_join_slow_burn"),
    fast: firing.includes("voice_join_fast_burn"),
    held: joinHeld === true,
    slowCovered: joinSlowCovered === true,
    ring: state.joinBurn ?? [],
  };
}
process.stdout.write(`${JSON.stringify(verdict)}\n`);
