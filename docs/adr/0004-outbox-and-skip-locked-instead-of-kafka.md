# 0004: Transactional outbox and leased workers instead of Kafka

**Status:** accepted

## Context
Background work (screening, submission, recovery, finality, webhooks) needs
reliable async processing. Writing to the database and publishing to a broker
separately can lose events or publish events for changes that rolled back.

## Decision
Write events to an `outbox` table in the same transaction as the state change;
each outbox row is an event (`evt_<id>`), readable through `GET /v1/events` and
pushed to webhooks. Workers claim work with a lease: one statement that picks
due rows with `FOR UPDATE SKIP LOCKED` and pushes their `next_attempt_at`
forward. A worker that dies simply lets its lease run out.

## Consequences
- No dual-write problem and no extra infrastructure.
- Any number of worker processes can run; each row goes to one at a time
  (`leases_hand_each_payment_to_one_worker` tests this).
- Delivery is at-least-once, so consumers must be idempotent (they already are).
- Add Kafka when we need fan-out to many consumers, replay or higher throughput.
  Kafka's exactly-once semantics would not remove the need for idempotent
  handling of external effects anyway.
