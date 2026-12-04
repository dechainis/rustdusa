# Reference Medusa

A plain Medusa 2.23.1 with the official starter's seed data: what rustdusa is checked against
from the cart on. No custom routes, modules, workflows or links. The one file added is
`src/subscribers/record-events.ts`, which writes every event to `EVENT_LOG` so the checker can
compare the events a run published.

`tools/check.sh` (see its header for the one-time setup) starts it twice per scenario, from fresh
copies of the seeded database, once alone and once behind rustdusa.

`src/scripts/seed.ts` is the seed of
[medusajs/medusa-starter-default](https://github.com/medusajs/medusa-starter-default) (MIT).
