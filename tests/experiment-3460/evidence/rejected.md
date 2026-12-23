# Size ideas that did not ship

Every number is for the bot program, linux/amd64, built from commit `8110ad0bb`.

## Smaller linking

The same object files were linked again with LLD. `icf` folds functions with identical machine code.

| LLD options | bytes | gzip -9 |
|---|---|---|
| none (today) | 21,767,376 | 9,661,313 |
| `-O2` | 21,766,544 | 9,649,379 |
| `--icf=safe` | 21,767,376 | 9,661,317 |
| `--icf=all` | 21,629,136 | 9,610,242 |
| `--icf=all -O2` | 21,628,304 | 9,597,552 |
| `--icf=all -O2 --build-id=none -z nosectionheader` | 21,627,544 | 9,596,679 |

The best result saves 0.7% under `gzip -9`. That is too little to pay for changed function addresses and a missing build id.

## A self-extracting program (UPX)

UPX packs the program, and the program unpacks itself into memory at every start.
Each version started five times, in alternating order, with production's 1/16 CPU and 256 MB limits.
The time runs from `docker start` to the `http_listening` log line.

| program | bytes | start, median (range) | private memory |
|---|---|---|---|
| today | 21,767,376 | 0.41 s (0.38 to 0.58) | 1.4 MB |
| UPX NRV | 9,336,176 | 1.80 s (1.78 to 2.51) | 22.0 MB |
| UPX LZMA | 7,156,204 | 6.85 s (6.68 to 7.25) | 22.0 MB |

In this test, both packed programs start slower and keep about 20 MB more private memory in a 256 MB container.
Neither reaches the target. The LZMA program alone is 8.9 times the compressed target.
[`upx.tsv`](upx.tsv) has all 15 starts. They ran on a busy shared server with no Discord or database connected.

## zstd image layers

The pinned wrangler can push zstd layers with `WRANGLER_CONTAINER_IMAGE_COMPRESSION=zstd`.
At level 3, `zstd` makes the bot program 9,650,439 bytes. Its gzip layer in the old image is 10,013,508 bytes, so the saving is 3.6%.
No zstd image was built or pushed. Whether Cloudflare's registry and hosts accept one was not tested.

## Not measured

- `panic = "abort"`: an existing test requires unwinding in the release profile.
- A static C library: `scripts/runtime-image-evidence.py --check-runtime` requires a dynamic, inventoried glibc.
