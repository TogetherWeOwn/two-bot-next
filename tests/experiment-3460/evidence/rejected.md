# Size ideas that did not ship

Every number is for the bot program, linux/amd64, built from commit `8110ad0bb`.

## Smaller linking

The same object files were linked again with LLD. `icf` folds functions with identical machine code.

| LLD options | bytes | gzip -9 |
|---|---|---|
| none (today) | 21,767,376 | 9,661,313 |
| `--icf=safe` | 21,767,376 | 9,661,313 |
| `--icf=all` | 21,629,136 | 9,610,242 |
| `--icf=all -O2 --build-id=none -z nosectionheader` | 21,627,544 | 9,596,679 |

The best result saves 0.6%. That is too little to pay for changed function addresses and a missing build id.

## A self-extracting program (UPX)

UPX packs the program, and the program unpacks itself into memory at every start.
Each version started five times, in alternating order, with production's 1/16 CPU and 256 MB limits.
The time runs from `docker start` to the `http_listening` log line.

| program | bytes | start, median (range) | private memory |
|---|---|---|---|
| today | 21,767,376 | 0.41 s (0.38 to 0.58) | 1.4 MB |
| UPX NRV | 9,336,176 | 1.80 s (1.78 to 2.51) | 22.0 MB |
| UPX LZMA | 7,156,204 | 6.85 s (6.68 to 7.25) | 22.0 MB |

The issue wants faster restarts. Both versions restart slower, and both keep 20 MB more memory on a 256 MB container.
They would not reach the target either: LZMA alone is nearly nine times the compressed target.

## zstd image layers

The pinned wrangler can push zstd layers with `WRANGLER_CONTAINER_IMAGE_COMPRESSION=zstd`.
At its level 3 the bot program takes 9.65 MB instead of 10.01 MB, which saves 3.6%.
Nothing here proves that Cloudflare's registry and hosts accept those layers, because this experiment made no deployment.

## Not measured

- `panic = "abort"`: an existing test requires unwinding in the release profile.
- A static C library: `scripts/runtime-image-evidence.py --check-runtime` requires a dynamic, inventoried glibc.
