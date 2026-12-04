import { appendFileSync } from "node:fs"
import type { SubscriberArgs, SubscriberConfig } from "@medusajs/framework"

// The only code added to the plain Medusa: with EVENT_LOG set, every event that reaches the bus is
// appended to that file, one JSON per line, so the scenario checker can compare the events a run
// published (whether Medusa or rustdusa published them).
export default async function recordEvents({ event }: SubscriberArgs<unknown>) {
  if (process.env.EVENT_LOG) {
    appendFileSync(process.env.EVENT_LOG, JSON.stringify({ name: event.name, data: event.data }) + "\n")
  }
}

export const config: SubscriberConfig = { event: "*" }
