# 0007: The Fedwire simulator runs as its own process and speaks ISO 20022

**Status:** accepted

## Context
Recovery is only meaningful if the rail remembers what it received after *our*
process dies. An in-process simulator dies with the service, so a crash test
against it proves nothing about the real failure.

## Decision
`fedsim` is a separate HTTP service. It accepts pacs.008 credit transfers,
answers pacs.028 status requests with pacs.002 reports (or 404 if it never saw
the message), dedupes by message ID, settles immediately (Fedwire is final),
keeps an account statement, injects faults (refuse before processing, process
and lose the response, reject) adjustable at runtime, and delivers inbound
wires to the core. The deterministic in-memory rail stays for the seeded chaos
harness, where reproducibility matters more than realism.

## Consequences
- The demo can kill or confuse the service and show recovery against a rail
  that still knows the truth.
- The client code (`rails::fedwire_http`) is the code a real connection would
  use, minus transport security and the Fed's certificates.
- The ISO 20022 subset is small and hand-mapped; a production connection
  would validate against the full schemas.
