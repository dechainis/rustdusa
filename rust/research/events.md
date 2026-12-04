# Events (to research before the first write is ported)

Open. What is known so far, from `node_modules/@medusajs/event-bus-redis/dist/services/event-bus-redis.js`
and from the events a scenario records:

- The bus is a BullMQ queue (`events-queue` by default) on Redis; jobs are added with
  `removeOnComplete: true`; a worker in each Medusa process runs the subscribers.
- Events of a workflow are grouped and released when it ends.
- A cart flow publishes module events (`cart.cart.created`, `cart.line-item.created`) and
  workflow events (`cart.created`, `cart.updated`): 13 events for `scenarios/cart-basic.json`.

To find out before porting a write: the exact job payload and options BullMQ stores, how
grouped events are staged, and the smallest faithful way to add a job from Rust (BullMQ's own
Lua script). The checker already compares the events of each scenario.
