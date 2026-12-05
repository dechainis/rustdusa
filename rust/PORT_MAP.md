# Port map: rustdusa

0 of 3 units have a Rust port.

## Ports

None yet: `rust-anything bridge` starts one.

## Not ported yet

In the order `analyze` suggests.

| Unit | Status | Lines | Exports | Readiness |
| --- | --- | ---: | ---: | ---: |
| `reference/medusa-config.ts` | ready | 42 | 0 | 88 |
| `reference/src/subscribers/` | ready | 10 | 0 | 92 |
| `reference/src/scripts/` | blocked | 1589 | 1 | 0 |

1 of these unit has no port on purpose (1 blocked, 0 kept in the original), so 2 units are left to port:

- `reference/src/scripts/`: blocked, Uses dynamic code (eval, code built at runtime or computed imports)

Regenerate with `rust-anything map --write`. Commit this file: when the original changes upstream, the next map marks every port whose recording it outdated.
