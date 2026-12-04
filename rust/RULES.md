# Port rules

Behavior the port must keep exactly, learned from corrections. Every agent prompt rust-anything writes includes these rules. Edit them by hand, or add one with `rust-anything rules --add`.

- A ported route answers a request only when it understands every part of it (query parameters, headers, credentials) and the data holds no case it was not checked against; anything else is forwarded to Medusa.
- Nothing specific to one store goes into rustdusa: no store name, data, key, custom route, subscriber or provider.
- Medusa's bugs and quirks are ported as they are and listed in docs/routes.md (200 {} for an unknown category id, currency codes matched in lower case, rows in physical order where Medusa has no ORDER BY); fixing one is its own change, with the user's yes.
- The key order of an answer is the order of Medusa's final field list; a level with * is written in the entity's definition order from medusa-model.json. Never sort keys or rows Medusa does not sort.
- Numbers are written as JavaScript prints them (1.0 from jsonb is 1); a number JavaScript would print differently makes the route decline.
- A figure goes in the README only when measured with bench/catalog.sh against Medusa on the same machine and data, back to back.
- A unit is checked against the plain Medusa in reference/, never only against a customized store.
- serde_json is built with float_roundtrip: without it a decimal read from Postgres or a file can be off by one bit and print differently from JavaScript.
