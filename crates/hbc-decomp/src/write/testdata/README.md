# Write path fixtures

Compiler output the unit tests patch, stored as hex text because `*.hbc` is
ignored in this repository. Each file is `hermesc -O -emit-binary` run on the
source next to it:

| Fixture | Source | Compiler |
| --- | --- | --- |
| `patch_v74.hex` | `patch.source.js` | hermes-engine 0.4.1 |
| `patch_v96.hex` | `patch.source.js` | hermes-compiler 0.14.0 |
| `patch_v98.hex` | `patch.source.js` | hermes-compiler 250829098.0.19 |
| `patch_v99.hex` | `patch.source.js` | hermes-compiler 260318099.0.9 |
| `large_v96.hex` | `large.source.js` | hermes-compiler 0.14.0 |

`many` in `large.source.js` takes 130 parameters, more than the 7 bits of a small
legacy header hold, so its header is stored out of line.
