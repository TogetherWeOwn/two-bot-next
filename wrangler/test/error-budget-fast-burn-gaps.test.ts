import { test } from "node:test";
import assert from "node:assert/strict";
import {
  EMPTY_STATE,
  evaluateMetrics,
  parseExposition,
  type MetricsAlertState,
} from "../src/alert-rules.ts";

const NOW = 3_000_000;

function body(extra: string[]): string {
  return ["# HELP x y", "# TYPE x gauge", ...extra, ""].join("\n");
}

function restLines(total: number, errors5xx: number): string[] {
  return [
    `two_bot_rest_requests_total{route="other",result="2xx"} ${total - errors5xx}`,
    `two_bot_rest_requests_total{route="other",result="5xx"} ${errors5xx}`,
  ];
}

function scrape(total: number, errors: number, state: MetricsAlertState, t: number) {
  return evaluateMetrics(parseExposition(body(restLines(total, errors))), state, t);
}

test("scrape gap during a firing burn holds the page without flapping", () => {
  let state: MetricsAlertState = EMPTY_STATE;
  let total = 100_000;
  let errors = 1_000;
  let t = NOW - 20 * 60;
  state = scrape(total, errors, state, t).state;
  let last = scrape(total, errors, state, t);
  for (let minute = 1; minute <= 20; minute += 1) {
    const burning = minute > 5;
    total += 167;
    errors += burning ? 2 : 0;
    t += 60;
    last = scrape(total, errors, state, t);
    state = last.state;
  }
  assert.ok(
    last.firing.includes("error_budget_fast_burn"),
    `burn must page before the gap, got: ${last.firing.join(", ")}`,
  );

  total += 517;
  errors += 7;
  t += 186;

  for (let minute = 1; minute <= 17; minute += 1) {
    total += 167;
    errors += 2;
    const next = scrape(total, errors, state, t);
    assert.ok(
      next.firing.includes("error_budget_fast_burn"),
      `page must hold through the gap (minute ${minute} after resume), got: ${next.firing.join(", ")}`,
    );
    state = next.state;
    t += 60;
  }

  const ring = state.errorBudgetBurn ?? [];
  assert.ok(ring.length >= 30 && ring.length <= 50, `ring must stay bounded near the feed length, got ${ring.length} snapshots`);
});

test("uncovered short window after a gap never opens a new page", () => {
  let state: MetricsAlertState = EMPTY_STATE;
  let total = 50_000;
  let errors = 500;
  let t = NOW - 18 * 60;
  state = scrape(total, errors, state, t).state;
  for (let minute = 1; minute <= 15; minute += 1) {
    total += 170;
    errors += 3;
    t += 60;
    state = scrape(total, errors, state, t).state;
  }
  for (let quiet = 0; quiet < 3; quiet += 1) {
    total += 170;
    t += 60;
    state = scrape(total, errors, state, t).state;
  }

  total += 390;
  errors += 7;
  t += 260;
  const next = scrape(total, errors, state, t);
  assert.ok(
    !next.firing.includes("error_budget_fast_burn"),
    "uncovered short window must wait for history, not page on unattributable errors",
  );
});
