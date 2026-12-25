# Event replay results for #3454

Synthetic data only. Not for merging.

`gateway_tests::event_replay_bench` connects `run_shard` to a mock Discord socket, a real PostgreSQL 18
database, the real leveling store and the real voice actor (250 ms timer). It has 100 members, 5 of them bots
and 10 opted out, 5 text channels and 4 voice channels that belong to events. It then compares what is stored
with what the events should store.

- `mixed`: 24% voice, the rest mostly messages. `messages`: messages only. `voice`: voice only.
- `production_windowed` keeps 48 events in flight. `production_burst` sends everything at once.
- `production_facts_windowed` also records community facts.
- Delay is added to each network packet to the database with `tc netem`.
- Builds alternate within each round, on one 4-core machine. `p50` and `p99` are from sending an event to its
  saved checkpoint.
- `events/s` without delay varies a lot between rounds, because the database shares the 4 cores.

## The voice fix (#3757) against main `0162cca1a`

558 joins and 504 leaves expected in each round.

| traffic | scenario | delay ms | events | build | rounds | events/s median (min–max) | p50 ms | p99 ms | checkpoints | transactions | refused voice commands | joins / leaves missing |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| voice | production_windowed | 0 | 1000 | main | 3 | 1204 (862–1238) | 39 | 49 | 1000 | 3352 | 1456–1521 | 405–408 / 442–462 |
| voice | production_windowed | 0 | 1000 | #3757 | 3 | 1110 (927–1282) | 42 | 57 | 1000 | 3027 | 0 | 0 / 0 |
| voice | production_burst | 0 | 1000 | main | 3 | 1279 (738–1339) | 427 | 773 | 1000 | 3353 | 1392–1584 | 410–427 / 434–464 |
| voice | production_burst | 0 | 1000 | #3757 | 3 | 745 (718–777) | 699 | 1323 | 1000 | 3880 | 0 | 0 / 0 |

## Message checkpoints and cooldown against #3757 `c80e53f60`

| traffic | scenario | delay ms | events | build | rounds | events/s median (min–max) | p50 ms | p99 ms | checkpoints | transactions | refused voice commands | joins / leaves missing |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| mixed | production_windowed | 1 | 500 | #3757 | 3 | 53 (49–57) | 897 | 1356 | 500 | 1841 | 0 | 0 / 0 |
| mixed | production_windowed | 1 | 500 | this change | 3 | 126 (109–127) | 274 | 1249 | 317 | 1255 | 0 | 0 / 0 |
| mixed | production_windowed | 0 | 1000 | #3757 | 3 | 532 (446–632) | 81 | 163 | 1000 | 3475 | 0 | 0 / 0 |
| mixed | production_windowed | 0 | 1000 | this change | 3 | 1056 (945–1578) | 38 | 150 | 592 | 2099 | 0 | 0 / 0 |
| messages | production_windowed | 0 | 1000 | #3757 | 3 | 576 (504–684) | 81 | 130 | 1000 | 3099 | 0 | 0 / 0 |
| messages | production_windowed | 0 | 1000 | this change | 3 | 2315 (2301–2328) | 12 | 93 | 330 | 675 | 0 | 0 / 0 |
| messages | production_windowed | 1 | 500 | #3757 | 3 | 45 (37–47) | 1049 | 1168 | 500 | 1619 | 0 | 0 / 0 |
| messages | production_windowed | 1 | 500 | this change | 3 | 132 (126–144) | 136 | 1319 | 200 | 720 | 0 | 0 / 0 |
| mixed | production_facts_windowed | 0 | 1000 | #3757 | 1 | 473 (473–473) | 89 | 223 | 1000 | 4288 | 0 | 0 / 0 |
| mixed | production_facts_windowed | 0 | 1000 | this change | 1 | 771 (771–771) | 57 | 109 | 592 | 3068 | 0 | 0 / 0 |
| voice | production_windowed | 0 | 1000 | #3757 | 1 | 788 (788–788) | 58 | 80 | 1000 | 3999 | 0 | 0 / 0 |
| voice | production_windowed | 0 | 1000 | this change | 1 | 606 (606–606) | 80 | 108 | 1000 | 4111 | 0 | 0 / 0 |
| voice | production_windowed | 0 | 1500 | #3757 | 8 | 842 (583–1045) | 54 | 86 | 1500 | 5870 | 0 | 0 / 0 |
| voice | production_windowed | 0 | 1500 | this change | 8 | 781 (599–988) | 59 | 94 | 1500 | 5964 | 0 | 0 / 0 |
| voice | production_windowed | 1 | 400 | #3757 | 4 | 124 (122–130) | 382 | 449 | 400 | 1746 | 0 | 0 / 0 |
| voice | production_windowed | 1 | 400 | this change | 4 | 129 (117–138) | 361 | 440 | 400 | 1757 | 0 | 0 / 0 |

In every run all events completed, no stored milestone or XP award was missing or doubled, and both builds
stored the same events and the same number of facts.

`p99` does not change: it is the start of a burst, where each member's first message earns XP and needs the
whole award transaction.

## Repeat it

```sh
git checkout opus/dec25-o-bot3454-bench
export TWO_GATEWAY_TEST_DATABASE_URL=postgresql://agent_test@localhost:5432/agent_test TWO_DATABASE_TLS=local-only
BENCH_MIX=mixed BENCH_SCENARIO=production_windowed BENCH_EVENTS=1000 cargo test --release -p two-bot --bin two-bot -- \
  gateway_tests::event_replay_bench::run_event_replay_bench --ignored --exact --nocapture
```

For the other builds, copy `event_replay_bench.rs` and its `mod` line to `0162cca1a` or `c80e53f60`.
