# Glossary

The original's terms, what they mean, and their name in Rust. Every unit uses these names.

| Term | Meaning | In Rust |
| --- | --- | --- |
| Front door | The Rust server in front of Medusa | `rust/app`, `main.rs` `router` |
| Forward (fallback) | Hand a request to Medusa unchanged | `proxy::Upstream::forward`, `store::or_forward` |
| Decline | A ported route finds a case it was not checked against and forwards | a route returning `Ok(None)` |
| Publishable key | The `x-publishable-api-key` of a storefront, linked to sales channels | `store::valid_publishable_key`, `answerable` |
| Sales channel | Where products are sold; filters products and stock | `channels` in `store/products.rs` |
| Auth context | The verified claims of a JWT (`req.auth_context`) | `auth::AuthContext`, `auth::bearer` |
| Actor | Who a token is for: `customer` or `user` (an admin) | `actor_type`, `actor_id` |
| Fields | The `fields` query parameter: which properties an answer carries | `fields::select` |
| Query config | A route's default and allowed fields | `model::RouteConfig`, `model::route` |
| Field tree | The field list as nested levels (`remoteQueryObjectFromString`) | `fields::Node`, `fields::tree` |
| Level | One entity's rows at one depth of the tree | `graph::Level` |
| Star level | A level asked for with `*`: all its columns | `Node::star` |
| Model | Medusa's entities, properties and relations, dumped as JSON | `model::Model`, `Entity`, `Prop` |
| Module | A Medusa package owning a set of tables (product, cart, pricing...) | the `module` of `graph::Graph` |
| Link | A relation between entities of two modules, kept in its own table | provided per route: `Graph::with_computed` |
| Identity map | The ORM's cache of rows loaded in a request; decides how a reference is written | `Graph::loaded` |
| Reference | A to-one relation nobody asked for, written `null`, `{ "id" }` or as a row | `graph.rs`, `columns_only` |
| Pivot | The table of a many-to-many relation | `Prop::pivot_table` |
| Calculated price | A variant's price for a region and currency, from the pricing module | `store::products::prices` |
| Price set | The prices of one variant or shipping option | `price_set_id` |
| Price preference | Whether a currency's or region's prices include tax | `tax_inclusive` in `prices` |
| Inventory quantity | Stock available to a sales channel for a variant | `store::products::inventory` |
| Soft delete | Rows are kept with `deleted_at` set | `Entity::soft_delete` |
| Workflow | Medusa's unit of write logic, with steps and compensation | not ported yet |
| Event | A message on the Redis bus after a write (`cart.created`) | not ported yet |
| Subscriber | Code run when an event arrives | not ported yet |
| Scenario | A chained write flow run against Medusa and rustdusa | `scenarios/*.json`, `tools/scenario_diff.py` |
| Case | One recorded request and Medusa's answer | `rust/app-cases/http/` |
