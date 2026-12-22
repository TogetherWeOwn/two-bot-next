# Can we remove 90% of the dependencies?

No. Issue [#3459](https://github.com/TogetherWeOwn/two-bot-next/issues/3459) is a miss, and no product code changed.

The five shipped builds use 239 outside packages at run time. A 90% cut allows 23. The published Discord, TLS and encryption packages, with everything they need, are already 86. We may not replace those with our own code, so 64% is the most anyone could cut.

| Build | Direct | Run time, direct and indirect | 90% cut allows | Must keep at least | Largest possible cut |
| --- | ---: | ---: | ---: | ---: | ---: |
| Bot | 40 | 182 | 18 | 69 | 62.1% |
| Music worker | 45 | 183 | 18 | 62 | 66.1% |
| Operator tools (`two-bot-cutover`) | 36 | 167 | 16 | 63 | 62.3% |
| Voice probe | 4 | 23 | 2 | 0 | not limited by the rule |
| Cloudflare Worker (npm) | 2 | 15 | 1 | 0 | not limited by the rule |
| **All builds, each package once** | **56** | **239** | **23** | **86** | **64.0%** |

Another 31 packages only run while the code compiles, such as macros. They are not in the table.

The real limit is lower than 64%. "Must keep at least" leaves out the encryption library that `rustls` runs on, a PostgreSQL driver, logging, audio decoding and the web server, which the bot and music worker also need.

## Run it

```sh
python3 tests/experiment-3459/measure.py
```

It takes about 5 seconds, compiles nothing and rewrites [results.json](results.json), which names every package. Measured on commit `8110ad0bb` with Cargo 1.100.0. Two runs gave identical files.

## How packages are counted

- **Run time.** The script reads Cargo's own release build plan for `x86_64-unknown-linux-gnu`, the only platform CI builds. `cargo tree` must give the same count or the script stops.
- **Two versions of one package** count as two.
- **Libraries outside Cargo.** The music worker's Dockerfile adds libdave, mlspp, nlohmann-json and OpenSSL. They count as four, and they are Discord voice encryption, so they stay.
- **Must keep at least.** The script makes an empty crate that uses only the packages below, at our locked versions, with their optional features off. It tries four TLS choices and keeps the smallest result.
  - Bot: `twilight-gateway`, `twilight-http`, `twilight-model`.
  - Music worker: `twilight-gateway`, `twilight-model`, `chacha20poly1305`.
  - Operator tools: `twilight-http`, `twilight-model`.
- **Left out.** Test-only packages, the fuzz workspace, and the C library in the base images.

## Ways around the limit

- **Drop TLS from the count.** The bot still needs 60.
- **Use another Discord library.** Serenity 0.12.5 with only its client, gateway, model and rustls features needs 122.
- **Copy the packages in.** A copy counts as a dependency, so the number stays the same.

## Smaller cuts that are possible

Nobody has built or tested these.

- **Cloudflare Worker, 15 to 2.** `pg` brings 14 packages. The `postgres` package is another PostgreSQL client and lists no dependencies. The total would go from 239 to 226, or 5.4%.
- **`sqlx`, up to 28 in the bot.** These 28 are used only through `sqlx`. A replacement driver would add some back, and every query would need a rewrite.
- **Voice probe, 23 to 2 or fewer.** The bot uses all 23 too, so the total would stay at 239.

A text search found no unused direct Rust dependency. `goes_away_if_we_stop_using` in `results.json` shows what each one brings on its own.
