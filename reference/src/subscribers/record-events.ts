import { appendFileSync } from "node:fs"
import type { SubscriberArgs, SubscriberConfig } from "@medusajs/framework"

// The only code added to the plain Medusa: with EVENT_LOG set, every event that reaches the bus is
// appended to that file, one JSON per line, so the scenario checker can compare the events a run
// published (whether Medusa or rustdusa published them).
// The metadata is logged without what differs by run (dates, the group's id): a module event's
// source, object and action, and whether the event was grouped.
// The same event with its full metadata (`created_at`, `published_at`, `eventGroupId`) also goes
// to `EVENT_LOG.raw`, which is not compared: it tells a job the bus delivered twice from an event
// published twice.
export default async function recordEvents({ event }: SubscriberArgs<unknown>) {
  if (process.env.EVENT_LOG) {
    const m = (event.metadata ?? {}) as Record<string, unknown>
    const metadata = { source: m.source, object: m.object, action: m.action, grouped: m.eventGroupId != null }
    const line = JSON.stringify({ name: event.name, data: event.data, metadata })
    const raw = JSON.stringify({ line, metadata: m, pid: process.pid, at: new Date().toISOString() })
    appendFileSync(process.env.EVENT_LOG + ".raw", raw + "\n")
    appendFileSync(process.env.EVENT_LOG, line + "\n")
  }
}

export const config: SubscriberConfig = { event: "*" }
