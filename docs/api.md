# Tessera API reference

API version `2026-12-01`.

This document describes the HTTP API of the Tessera service: the client API under `/v1`, the operations API under `/internal`, events and webhooks, and the settings that control access. The code in `crates/api/src/http.rs` is the source of truth. If this document and the code disagree, the code is right and this document needs fixing.

## Contents

1. [Conventions](#1-conventions)
2. [Objects](#2-objects)
3. [Client API (`/v1`)](#3-client-api-v1)
4. [Payment lifecycle](#4-payment-lifecycle)
5. [Inbound transfers](#5-inbound-transfers)
6. [Events and webhooks](#6-events-and-webhooks)
7. [Operations API (`/internal`)](#7-operations-api-internal)
8. [Environment variables](#8-environment-variables)

---

## 1. Conventions

### Base URL

The service listens on `TESSERA_ADDR`, which defaults to `127.0.0.1:8080`. The examples use:

```
http://127.0.0.1:8080
```

There is no TLS inside the service. Put it behind a proxy that terminates TLS before exposing it.

`GET /health` returns the plain text `ok`. It needs no token and is not rate limited.

### Authentication

Every request except `/health` and `/dashboard` sends a token in the `Authorization` header:

```
Authorization: Bearer <token>
```

There are five kinds of token.

| Token | Used for | Where it comes from |
|---|---|---|
| Client secret key (`sk_test_...`) | All `/v1` endpoints | Returned once when operations staff create the client, or when they rotate the key. Only a SHA-256 hash is stored. |
| Admin token | Most `/internal` endpoints | `TESSERA_ADMIN_TOKEN`. Required, at least 16 characters. |
| Fed connection token | `/internal/fedwire/*` | `TESSERA_FED_TOKEN`. If unset, the admin token is accepted there. |
| Metrics token | `/internal/metrics` | `TESSERA_METRICS_TOKEN`. The admin token is always accepted too. |
| Reviewer token | Compliance decisions (review, release, freeze, and so on) | `TESSERA_REVIEWER_TOKENS`, one token per named reviewer. Checked at startup. If none are set, the service starts only with `TESSERA_DEMO_REVIEWERS=on` or the dashboard on, and the admin token is used (demo mode). See [Reviewer tokens and dual control](#reviewer-tokens-and-dual-control). |

A missing or wrong client key returns `401` with code `invalid_api_key`. A missing or wrong operations token returns `401` with code `invalid_token`. Tokens are compared by their SHA-256 digests, so the time a comparison takes does not reveal how much of a token was right. An empty token never matches.

### API version header

Every response carries `Tessera-Version: 2026-12-01`. A request may send the same header to pin the version. A value the server does not support returns `400` with code `api_version_invalid` and `param` set to `Tessera-Version`. The only supported version is `2026-12-01`. Leaving the header out is fine.

### Request and response format

- Request bodies are JSON, except the two Fed connection endpoints, which take ISO 20022 XML. The server does not check `Content-Type`. Send `application/json` anyway.
- Bodies larger than 256 KiB are refused with `413` and code `body_too_large`.
- Responses are JSON. Object keys appear in alphabetical order. The examples below follow that order. Webhook bodies are the one exception (see [Payload](#payload)).
- A request that takes longer than 30 seconds is stopped and returns `503` with code `request_timeout`. It is safe to retry it with the same `Idempotency-Key`.

### Amounts

All amounts are integers in the smallest unit of the currency. For USD that is cents: `1050` means $10.50. Fractional numbers such as `10.5` are refused. Client balances are always USD. USDC (a dollar stablecoin on the Base network) is only a payout and deposit rail; deposits are converted to USD cents on arrival.

The one place that uses a different unit is the treasury endpoint, which takes USDC base units (6 decimal places, so `1000000` is 1 USDC).

### IDs

IDs carry a prefix that says what they are.

| Prefix | Object | Example |
|---|---|---|
| `acct_` | Client account | `acct_01jfz7c3d5e7f9g1h3j5k7m9np` |
| `pay_` | Payment | `pay_01jfz8k2m4q7r9t1v3w5x7y9za` |
| `cp_` | Counterparty | `cp_01jfz8a1b2c3d4e5f6g7h8j9kq` |
| `inb_` | Inbound transfer | `inb_01jfz9r2s4t6v8w0x2y4z6a8bc` |
| `jrnl_` | Ledger journal | `jrnl_01jfz8k2m5a7b9c1d3e5f7g9hk` |
| `txn_` | Balance transaction (one ledger entry) | `txn_4812` |
| `evt_` | Event | `evt_9031` |
| `req_` | Request ID | `req_01jfz8k3n6p8q0r2s4t6v8w0xy` |

Most suffixes are lowercase ULIDs (sortable unique IDs), so IDs of the same kind sort by creation time. `txn_` and `evt_` use increasing integers.

Each payment also has an internal message ID, `msg_` followed by the payment ID (for example `msg_pay_01jfz8k2m4q7r9t1v3w5x7y9za`). It does not appear in the payment object. It is the ID a rail sees, and the ID a Fedwire return refers to.

### Metadata

Payments and counterparties accept `metadata`: an object of up to 20 keys, each key 1 to 40 characters, each value a string of at most 500 characters. Control characters and invisible formatting characters (such as zero-width spaces and right-to-left overrides) are refused. Lengths are counted in UTF-8 bytes. Omitted or `null` metadata is stored as `{}`.

### Idempotency

An idempotent request can be sent more than once and has the same effect as sending it once. Requests that create something need an `Idempotency-Key` header, so that a client can retry after a timeout without creating a second payment.

**Endpoints that require the header:**

| Endpoint | Key scope |
|---|---|
| `POST /v1/payments` | The client |
| `POST /v1/counterparties` | The client |
| `POST /internal/clients` | Shared by all operations callers |
| `POST /internal/treasury/usdc` | Shared by all operations callers |

The key must be 1 to 255 characters after trimming spaces. Use a random UUID. Do not put personal data in it. A missing or overlong key returns `400` with code `idempotency_key_required` and `param` set to `Idempotency-Key`.

**How a key behaves:**

- The first request with a key does its work, and the response (status and body) is stored in the same database transaction as the work.
- A later request with the same key, method, path and body gets the stored response again, with the header `Idempotent-Replayed: true`. The status code is the original one. Key order inside the JSON body does not matter when comparing bodies.
- The same key with a different body (or a different endpoint) returns `409` with type `idempotency_error` and code `idempotency_key_reused`.
- If the first request is still running, a duplicate waits up to 3 seconds for it to finish. If it is still running after that, the duplicate returns `409` with code `request_in_progress`. Retry shortly.
- Business declines are stored and replayed too. For example, a payment refused with `402 balance_insufficient` returns the same `402` on every retry with that key, even if money has arrived since. Use a new key to try again.
- Validation errors (`400`) and authentication errors happen before the key is claimed, so they are not stored. Fix the request and retry with the same key.
- For `POST /v1/payments`, a retry is answered from the stored response before any other check. A payment created before the account was frozen is still returned on retry.
- Keys are deleted 24 hours after they were first used. After that, the same key starts a new request.

State-changing calls on an existing resource (cancel, review, release, assign, return, freeze, counterparty decisions) do not take a key. They are idempotent by meaning: repeating one that already took effect returns the resource unchanged. `POST /v1/deposit_address` also needs no key, because a client has only one address. `POST /internal/clients/{id}/rotate_key` is the exception: every call makes a new key.

### ETags and `If-Match`

A payment has a version number that goes up on every change. It is returned in the `ETag` header as a quoted number, for example `ETag: "7"`, by these endpoints:

- `POST /v1/payments`, on a `202` and on a replay of a `202`. The value is always `"1"`, the version that the stored response body describes. If the payment has changed since, an `If-Match: "1"` gets `412`.
- `GET /v1/payments/{id}`
- `POST /v1/payments/{id}/cancel`
- `POST /internal/payments/{id}/review`

`POST /v1/payments/{id}/cancel` and `POST /internal/payments/{id}/review` accept `If-Match` with that value. The server accepts `"7"`, `W/"7"` and a bare `7`. If the payment has changed since, the request returns `412` with code `precondition_failed`, and the response carries the current `ETag`. Fetch the payment again and decide whether to retry. A value that is not a number returns `400` with code `parameter_invalid` and `param` set to `If-Match`.

Two cases ignore a stale `If-Match` and return the payment unchanged: cancelling a payment that is already `canceled`, and a review decision that already took effect (blocking a payment that is `blocked`, or an approval by a reviewer who approved the payment before it left manual review). A reviewer who repeats an approval while the payment is still in `manual_review` is not in this group: a stale `If-Match` there returns `412`.

### Pagination

List endpoints use cursor pagination. Items are always returned newest first.

| Parameter | Meaning |
|---|---|
| `limit` | Items per page, 1 to 100. Default 10. |
| `starting_after` | An item ID. Returns items older than it (the next page). |
| `ending_before` | An item ID. Returns items newer than it (the previous page). |

Sending both cursors returns `400` with code `parameter_invalid` and `param` set to `starting_after`. A `limit` outside 1 to 100 returns `400` with `param` set to `limit`. A query string that cannot be parsed at all (for example `limit=abc`) returns `400 parameter_invalid` with `param` set to `query`.

A list response looks like this:

```json
{
  "data": [],
  "has_more": false,
  "object": "list",
  "url": "/v1/payments"
}
```

`has_more` says whether more items exist beyond this page in the direction you paged.

The response also carries an RFC 8288 `Link` header with relative URLs when there is an adjacent page. `rel="next"` points to older items and `rel="prev"` to newer items. Filters such as `status` are kept in the links.

```
Link: </v1/payments?limit=10&starting_after=pay_01jfz8k2m4q7r9t1v3w5x7y9za&status=completed>; rel="next"
```

What each cursor must look like:

| List | Cursor |
|---|---|
| `/v1/payments` | a `pay_` ID: the prefix, then letters and digits |
| `/v1/counterparties` | a `cp_` ID: the prefix, then letters and digits |
| `/v1/inbound_transfers` | an `inb_` ID: the prefix, then letters and digits |
| `/v1/events` | an `evt_` ID: the prefix, then digits only |
| `/v1/balance_transactions` | a `txn_` ID: the prefix, then digits only |

A cursor is at most 64 characters. Every list answers a malformed cursor the same way: `400` with code `parameter_invalid`, and `param` set to the parameter that carried it (`starting_after` or `ending_before`). A well-formed cursor does not have to be an existing item. Items are compared with it in ID order, so it still marks a position in the list.

### Expanding related data

`GET /v1/payments/{id}` accepts `expand[]=events` (or `expand=events`). The response then includes the payment's audit trail in `events`. This is the only expandable field. Unknown expand values are ignored.

### Rate limits

Requests are counted per source IP address in a fixed window. The default is 1000 requests per 60 seconds (`TESSERA_RATE_LIMIT`, `TESSERA_RATE_WINDOW_SECS`). The limit is counted before authentication, so made-up tokens do not get their own allowance. The address is the one the TCP connection comes from. Behind a proxy, every client therefore shares the proxy's address and its allowance. Each server process counts separately, so with several instances the real limit is higher.

Responses carry:

| Header | Meaning |
|---|---|
| `X-RateLimit-Limit` | Requests allowed per window |
| `X-RateLimit-Remaining` | Requests left in this window |
| `X-RateLimit-Reset` | Seconds until the window resets |

Over the limit, the server returns `429` with type `rate_limit_error`, code `rate_limit_exceeded`, and a `Retry-After` header in seconds.

`/health` is not counted. A request refused for an unsupported `Tessera-Version` is answered before the limit is checked and has no rate limit headers.

### Request IDs

Every response has a `Request-Id` header such as `req_01jfz8k3n6p8q0r2s4t6v8w0xy`. Every error response also carries the same ID in its body as `error.request_id`. Quote it when you report a problem.

### Errors

Errors use HTTP status codes and a JSON body:

```json
{
  "error": {
    "code": "parameter_invalid",
    "message": "amount must be a positive integer number of cents (e.g. 1050 for $10.50).",
    "param": "amount",
    "request_id": "req_01jfz8k3n6p8q0r2s4t6v8w0xy",
    "type": "invalid_request_error"
  }
}
```

| Field | Meaning |
|---|---|
| `type` | The broad class of error (table below). |
| `code` | A stable, machine-readable code. Branch on this. |
| `message` | A human-readable explanation. It may change. |
| `param` | The parameter or header at fault, when there is one. Omitted otherwise. Nested fields use dots, for example `beneficiary.routing_number`. |
| `request_id` | The request ID, as in the `Request-Id` header. |

Error types:

| Type | Meaning |
|---|---|
| `invalid_request_error` | The request is wrong, refers to something that does not exist, or conflicts with the current state. |
| `idempotency_error` | A problem with the `Idempotency-Key`. |
| `authentication_error` | Missing or wrong token. |
| `permission_error` | The caller is known but may not do this. |
| `payment_error` | A payment was declined for a business reason. |
| `rate_limit_error` | Too many requests. |
| `api_error` | A problem on the server side or with a dependency. |

All error codes:

| HTTP | Type | Code | When |
|---|---|---|---|
| 400 | `invalid_request_error` | `parameter_invalid` | A parameter, query parameter or header has a bad value. |
| 400 | `invalid_request_error` | `parameter_missing` | A required parameter is missing (`beneficiary`, `reviewer`, `client`). |
| 400 | `invalid_request_error` | `invalid_json` | The body is not valid JSON. |
| 400 | `invalid_request_error` | `invalid_body` | The body is valid JSON with the wrong shape, or is not UTF-8 XML on the Fed endpoints. |
| 400 | `invalid_request_error` | `idempotency_key_required` | `Idempotency-Key` is missing or longer than 255 characters. |
| 400 | `invalid_request_error` | `api_version_invalid` | Unsupported `Tessera-Version`. |
| 400 | `invalid_request_error` | `rail_unavailable` | The requested rail (or USDC deposits) is not enabled on this deployment. |
| 400 | `invalid_request_error` | `invalid_request` | The request breaks a business rule checked in the store. The message says which (for example, no deposit addresses left, or an inbound transfer in the wrong state). Also used for a 4xx error from the HTTP framework that has no more specific code (see below). |
| 400 | `invalid_request_error` | `invalid_message` | A Fed message (pacs.008 or pacs.004) could not be parsed or failed a check. |
| 401 | `authentication_error` | `invalid_api_key` | `/v1`: missing or unknown secret key. |
| 401 | `authentication_error` | `invalid_token` | `/internal`: missing or wrong operations token. |
| 402 | `payment_error` | `balance_insufficient` | The available balance is less than the payment amount. |
| 403 | `permission_error` | `account_frozen` | The client is frozen and cannot create payments. |
| 404 | `invalid_request_error` | `resource_missing` | The object does not exist or does not belong to the caller. Also returned for an unknown path ("No such endpoint.") and by the demo endpoints when the dashboard is off. |
| 405 | `invalid_request_error` | `method_not_allowed` | The path exists but does not support this HTTP method. |
| 409 | `invalid_request_error` | `invalid_state` | A state change is not allowed from the payment's current status. |
| 409 | `invalid_request_error` | `payment_not_cancelable` | The payment can no longer be canceled. |
| 409 | `invalid_request_error` | `counterparty_not_payable` | The counterparty is not `active` or is blocked, or an inline beneficiary matches such a counterparty. |
| 409 | `idempotency_error` | `idempotency_key_reused` | The key was used before with a different request. |
| 409 | `idempotency_error` | `request_in_progress` | The first request with this key is still running. |
| 412 | `invalid_request_error` | `precondition_failed` | `If-Match` no longer matches the payment's version. |
| 413 | `invalid_request_error` | `body_too_large` | The body is larger than 256 KiB. |
| 429 | `rate_limit_error` | `rate_limit_exceeded` | Over the rate limit. See `Retry-After`. |
| 500 | `api_error` | `internal_error` | Unexpected server error. Safe to retry with the same `Idempotency-Key`. |
| 502 | `api_error` | `simulator_unreachable` | Demo only: the Fedwire simulator did not answer. |
| 502 | `api_error` | `chain_unavailable` | Demo only: the chain node could not be reached. |
| 502 | `api_error` | `chain_error` | Demo only: sending the test USDC transfer failed. |
| 503 | `api_error` | `chain_unavailable` | `POST /internal/treasury/usdc` could not read the payout vault. Nothing was recorded. Safe to retry with the same `Idempotency-Key`. |
| 503 | `api_error` | `request_timeout` | The request took longer than 30 seconds. Safe to retry with the same `Idempotency-Key`. |

Errors raised by the HTTP framework itself (any 4xx or 5xx response without a JSON error body) are rewritten into the same JSON format, with `request_id` and without `param`. An unknown path is `404 resource_missing` ("No such endpoint."), a wrong method is `405 method_not_allowed`, and a body over 256 KiB is `413 body_too_large`. Any other 4xx gets code `invalid_request` with the framework's message, and any 5xx gets type `api_error` and code `internal_error`. The HTTP status code stays as it was.

---

## 2. Objects

### Payment

```json
{
  "amount": 125000,
  "beneficiary": {
    "account_number": "000123456789",
    "name": "Acme Supplies LLC",
    "routing_number": "026009593",
    "type": "bank_account"
  },
  "counterparty": null,
  "created": 1796650212,
  "currency": "usd",
  "description": "Invoice 2291",
  "failure": null,
  "id": "pay_01jfz8k2m4q7r9t1v3w5x7y9za",
  "metadata": { "order_id": "8812" },
  "object": "payment",
  "rail": "fedwire",
  "rail_reference": "20261207TSRASIM1000002",
  "status": "completed",
  "value_date": "2026-12-07"
}
```

| Field | Type | Meaning |
|---|---|---|
| `id` | string | `pay_` ID. |
| `object` | string | Always `payment`. |
| `amount` | integer | USD cents. |
| `currency` | string | Always `usd`. |
| `rail` | string | `fedwire` (a USD wire) or `base_usdc` (USDC on Base). |
| `status` | string | See [Payment lifecycle](#4-payment-lifecycle). |
| `beneficiary` | object | Who is paid. A copy is stored with the payment, so it does not change if a saved counterparty changes later. See [Beneficiary](#beneficiary). |
| `description` | string or null | Free text sent with the payment as remittance information. |
| `metadata` | object | Your own key-value data. |
| `rail_reference` | string or null | The rail's reference once it has accepted the payment: the IMAD for Fedwire, the transaction hash for USDC. The IMAD (Input Message Accountability Data) is the Fed's unique reference for a wire. |
| `counterparty` | string or null | The `cp_` ID the payment was made to, if it was made to a saved counterparty. |
| `return_reference` | string | Only present after a settled wire was returned. The Fed's reference for the return. |
| `failure` | object or null | Why the payment did not complete: `{"code": ..., "message": ...}`. Codes include `compliance_block` (blocked in review), `returned` (sent back after settlement), `rail_rejected` (refused by the rail), or a short reason code supplied by the rail. |
| `value_date` | string or null | `YYYY-MM-DD`. For Fedwire, the business day the wire settles. Set when the payment is approved and moved forward if it misses the day's window. Always `null` for USDC. |
| `created` | integer | Unix time in seconds. |
| `events` | array | Only with `expand[]=events`. The audit trail (below). |
| `approvals` | array | Only in operations responses for payments that went through manual review. |

**Payment event** (an item of `events`):

| Field | Meaning |
|---|---|
| `from` | Previous status, or `null` for the first event. |
| `to` | New status. Equal to `from` when a review approval was recorded without changing status. |
| `actor` | Who made the change: `api`, `screening`, `submitter`, `recovery`, `finality`, `rail`, or `compliance` (a human reviewer). |
| `note` | Explanation, or `null`. Notes written by screening and by reviewers are removed in the client API. |
| `at` | Unix time in seconds. |

Client responses show human reviewers as `compliance` and never include the reason a payment was held. Telling a client that a beneficiary matched a sanctions list could warn the wrong people. Operations endpoints show the full notes and `reviewer:<name>` as the actor.

**Approval** (an item of `approvals`):

| Field | Meaning |
|---|---|
| `action` | `approve` (a payment), `release`, `assign` or `return` (an inbound transfer). |
| `round` | For payments, the review round the approval belongs to. The first time a payment enters `manual_review` is round 1. Each later return to `manual_review` from another status (for example when the destination was blocked after approval) starts a new round. Always `0` for inbound transfers. |
| `reviewer` | The reviewer's name. |
| `note` | The reviewer's note. For `assign`, the `acct_` ID the reviewer chose. |
| `at` | Unix seconds. |

`approvals` lists every approval ever given for the object, across all actions and rounds. Only some of them count toward a decision; see [Reviewer tokens and dual control](#reviewer-tokens-and-dual-control).

### Beneficiary

A beneficiary is either a bank account (paid over Fedwire) or a wallet (paid in USDC on Base). In responses it has a `type` field. In requests, `type` is not needed; the `rail` decides which fields are read.

Bank account (`"type": "bank_account"`, rail `fedwire`):

| Field | Rules |
|---|---|
| `name` | Required. 1 to 140 characters. No control or invisible formatting characters. |
| `routing_number` | Required. A valid 9-digit ABA routing number (the US bank identifier; the check digit is verified). |
| `account_number` | Required. 1 to 17 letters or digits. |

Wallet (`"type": "wallet"`, rail `base_usdc`):

| Field | Rules |
|---|---|
| `name` | Required. The owner's name, used for sanctions screening. Same rules as above. |
| `address` | Required. `0x` followed by 40 hex digits. If the address mixes upper and lower case it must carry a valid EIP-55 checksum (a capitalization pattern that catches typos). The zero address is refused. Stored in lowercase. |

### Counterparty

A beneficiary saved once, screened when it is saved, and then paid by ID.

```json
{
  "beneficiary": {
    "account_number": "000123456789",
    "name": "Acme Supplies LLC",
    "routing_number": "026009593",
    "type": "bank_account"
  },
  "blocked": false,
  "created": 1796649000,
  "id": "cp_01jfz8a1b2c3d4e5f6g7h8j9kq",
  "metadata": {},
  "object": "counterparty",
  "status": "active"
}
```

| Field | Meaning |
|---|---|
| `status` | `active` (can be paid), `pending_review` (screening found a possible match; compliance must decide) or `rejected`. |
| `blocked` | Compliance can block a counterparty at any time. A blocked counterparty cannot be paid. |

The destination of a counterparty (routing and account number, or wallet address) never changes. One client has at most one counterparty per destination. Account numbers are compared without regard to case, and wallet addresses in lowercase.

### Account

```json
{
  "account_number": "4821937065",
  "frozen": false,
  "id": "acct_01jfz7c3d5e7f9g1h3j5k7m9np",
  "name": "Northwind Traders",
  "object": "account",
  "routing_number": "021000021",
  "usdc_deposit_address": "0x5a0b54d5dc17e0aadc383d2db43b0a0d3e029c4c"
}
```

`account_number` (10 digits) and `routing_number` are what a sender puts on a wire to this client. `usdc_deposit_address` is `null` until the client asks for one. A frozen client cannot create payments, its approved payments are not sent, and its incoming funds are held for review.

### Balance

```json
{
  "available": [{ "amount": 375000, "currency": "usd" }],
  "held": [{ "amount": 125000, "currency": "usd" }],
  "object": "balance"
}
```

`available` is what the client can spend. `held` is reserved for payments in progress and for incoming funds under review.

### Balance transaction

One ledger entry on the client's account, seen from the client's side: a positive amount means that part of the balance went up.

```json
{
  "amount": -125000,
  "bucket": "available",
  "created": 1796650212,
  "currency": "usd",
  "description": "hold for outbound payment",
  "id": "txn_4812",
  "journal": "jrnl_01jfz8k2m5a7b9c1d3e5f7g9hk",
  "object": "balance_transaction",
  "payment": "pay_01jfz8k2m4q7r9t1v3w5x7y9za"
}
```

| Field | Meaning |
|---|---|
| `bucket` | `available` or `held`. Placing a hold creates two entries: minus on `available`, plus on `held`. |
| `journal` | The ledger journal the entry belongs to. Every journal balances to zero. |
| `payment` | The related payment, or `null` (for example, for an incoming transfer). |
| `description` | The journal's description, for example `hold for outbound payment`, `release hold: canceled`, `outbound payment accepted by rail`, `outbound payment returned by rail`, `settled payment returned by the beneficiary's bank`, `inbound wire <IMAD> from <name>`, `USDC deposit <tx hash>:<n>`. |

### Inbound transfer

Money that arrived for a client: a Fedwire wire or a USDC deposit.

```json
{
  "amount": 250000,
  "beneficiary_ref": "4821937065",
  "client": "acct_01jfz7c3d5e7f9g1h3j5k7m9np",
  "created": 1796651000,
  "currency": "usd",
  "id": "inb_01jfz9r2s4t6v8w0x2y4z6a8bc",
  "object": "inbound_transfer",
  "originator_name": "Globex Corporation",
  "rail": "fedwire",
  "rail_message_id": "20261207QMGFT01500001",
  "return_reference": null,
  "status": "credited"
}
```

| Field | Meaning |
|---|---|
| `rail` | `fedwire` or `base_usdc`. |
| `rail_message_id` | The IMAD of the wire, or `<tx hash>:<n>` for a USDC deposit. Redelivery of the same message is ignored. |
| `amount` | USD cents. For USDC, whole cents only; the sub-cent remainder is kept as a fee. |
| `client` | The client it was matched to, or `null` while unmatched. |
| `status` | See [Inbound transfers](#5-inbound-transfers). |
| `originator_name` | The sender's name for a wire, or the sending address for USDC. |
| `beneficiary_ref` | The account number on the wire, or the deposit address. |
| `return_reference` | The Fed's reference once a return has settled. |

Operations endpoints also include `screening_note` and `return_reason`, and `approvals` where relevant. The client API never shows those.

### Event

See [Events and webhooks](#6-events-and-webhooks).

---

## 3. Client API (`/v1`)

All `/v1` endpoints need `Authorization: Bearer sk_test_...`. A client only ever sees its own objects. Asking for another client's object returns `404`.

The examples assume:

```bash
API=http://127.0.0.1:8080
KEY=sk_test_...   # the client's secret key
```

Every endpoint can also return `400 api_version_invalid`, `401 invalid_api_key`, `429 rate_limit_exceeded`, `500 internal_error` and `503 request_timeout`. These are not repeated below.

### Summary

| Method | Path | Purpose |
|---|---|---|
| GET | `/v1/account` | The client's account details. |
| POST | `/v1/deposit_address` | Get (or assign) the client's USDC deposit address. |
| POST | `/v1/counterparties` | Save a beneficiary. |
| GET | `/v1/counterparties` | List saved counterparties. |
| GET | `/v1/counterparties/{id}` | Get one counterparty. |
| POST | `/v1/payments` | Create a payment. |
| GET | `/v1/payments` | List payments. |
| GET | `/v1/payments/{id}` | Get one payment. |
| POST | `/v1/payments/{id}/cancel` | Cancel a payment that has not been sent. |
| GET | `/v1/balance` | Available and held balances. |
| GET | `/v1/balance_transactions` | List ledger entries on the account. |
| GET | `/v1/events` | List events. |
| GET | `/v1/inbound_transfers` | List incoming wires and deposits. |

### GET /v1/account

Returns the client's account: the account and routing numbers to give to senders, the USDC deposit address if one has been assigned, and whether the account is frozen.

```bash
curl -s $API/v1/account -H "Authorization: Bearer $KEY"
```

Response `200`: an [Account](#account).

### POST /v1/deposit_address

Returns the client's USDC deposit address on Base, assigning one from the pool the first time. Calling it again returns the same address. No body and no `Idempotency-Key`.

USDC sent to this address is credited once it is final: `BASE_CONFIRMATIONS` blocks deep, and also at or below the chain's "safe" block unless the service runs with `BASE_FINALITY=confirmations`. It is converted to USD at one cent per 10,000 base units (1 USDC = 100 cents).

```bash
curl -s -X POST $API/v1/deposit_address -H "Authorization: Bearer $KEY"
```

Response `200`:

```json
{
  "address": "0x5a0b54d5dc17e0aadc383d2db43b0a0d3e029c4c",
  "network": "base",
  "object": "deposit_address",
  "token": "usdc"
}
```

Errors:

| HTTP | Code | When |
|---|---|---|
| 400 | `rail_unavailable` | USDC is not enabled on this deployment (`param`: `rail`). |
| 400 | `invalid_request` | The pool of deposit addresses is empty. |

### POST /v1/counterparties

Saves a beneficiary so it can be paid by ID. The beneficiary is screened against the sanctions list when it is saved. A clear result makes it `active`. A possible match makes it `pending_review`, and it cannot be paid until compliance activates it.

Saving a destination the client has already saved returns the existing counterparty with status `200` and creates nothing. A new counterparty returns `201`.

Requires `Idempotency-Key`.

| Parameter | Required | Meaning |
|---|---|---|
| `rail` | yes | `fedwire` or `base_usdc`. Decides which beneficiary fields are needed. |
| `beneficiary` | yes | See [Beneficiary](#beneficiary). |
| `metadata` | no | See [Metadata](#metadata). |

```bash
curl -s -X POST $API/v1/counterparties \
  -H "Authorization: Bearer $KEY" \
  -H "Content-Type: application/json" \
  -H "Idempotency-Key: 6f1c2b9e-4a7d-4f3e-9b8a-2d5c7e1f0a94" \
  -d '{
    "rail": "fedwire",
    "beneficiary": {
      "name": "Acme Supplies LLC",
      "routing_number": "026009593",
      "account_number": "000123456789"
    }
  }'
```

Response `201` (or `200` for an existing destination): a [Counterparty](#counterparty).

Errors:

| HTTP | Code | When |
|---|---|---|
| 400 | `idempotency_key_required` | No key. |
| 400 | `invalid_json`, `invalid_body` | Bad body. |
| 400 | `parameter_invalid` | `rail`, `beneficiary.name`, `beneficiary.routing_number`, `beneficiary.account_number`, `beneficiary.address` or `metadata` is wrong. |
| 400 | `parameter_missing` | No `beneficiary`. |
| 409 | `idempotency_key_reused`, `request_in_progress` | See [Idempotency](#idempotency). |

### GET /v1/counterparties

Lists the client's counterparties, newest first. Takes `limit`, `starting_after` and `ending_before` (see [Pagination](#pagination)).

```bash
curl -s "$API/v1/counterparties?limit=20" -H "Authorization: Bearer $KEY"
```

Response `200`: a list of [Counterparty](#counterparty) objects with `url` `/v1/counterparties`.

Errors: `400 parameter_invalid` for a bad `limit`, both cursors, or a cursor that is not a `cp_` ID.

### GET /v1/counterparties/{id}

```bash
curl -s $API/v1/counterparties/cp_01jfz8a1b2c3d4e5f6g7h8j9kq -H "Authorization: Bearer $KEY"
```

Response `200`: a [Counterparty](#counterparty).

Errors: `404 resource_missing` ("No such counterparty.").

### POST /v1/payments

Creates an outbound payment from the client's available USD balance. The amount moves to `held` at once, and the payment starts in `created`. Screening and sending happen in the background, so the response is `202 Accepted`. Follow progress with webhooks, `GET /v1/events` or `GET /v1/payments/{id}`.

Requires `Idempotency-Key`.

| Parameter | Required | Meaning |
|---|---|---|
| `amount` | yes | Positive integer, USD cents. At most 10,000,000,000,000 (a sanity bound). |
| `currency` | yes | `usd` (any case). Balances are always USD. Pick the payout rail with `rail`. |
| `rail` | yes | `fedwire` or `base_usdc`. |
| `beneficiary` | one of these two | An inline [Beneficiary](#beneficiary) for this rail. |
| `counterparty` | one of these two | A `cp_` ID. The counterparty must be `active`, not blocked, and of the right kind for the rail. |
| `description` | no | At most 140 characters, no control or invisible formatting characters. Sent to the beneficiary as remittance information. |
| `metadata` | no | See [Metadata](#metadata). |

A payment goes to manual review instead of straight to approval when any of these is true:

- the beneficiary's name is a possible match on the sanctions list;
- the wallet address is on the sanctions list;
- the amount is above the client's review threshold (default 10,000,000 cents, which is $100,000);
- the destination is saved as a counterparty that is blocked, rejected or pending review.

An inline beneficiary whose destination matches one of the client's blocked or unapproved counterparties is refused outright with `409 counterparty_not_payable`, so typing the details in does not get around a block.

```bash
curl -s -X POST $API/v1/payments \
  -H "Authorization: Bearer $KEY" \
  -H "Content-Type: application/json" \
  -H "Idempotency-Key: 0b8e5d3a-6c21-4f7e-a9d4-71e2c5b8f036" \
  -d '{
    "amount": 125000,
    "currency": "usd",
    "rail": "fedwire",
    "beneficiary": {
      "name": "Acme Supplies LLC",
      "routing_number": "026009593",
      "account_number": "000123456789"
    },
    "description": "Invoice 2291",
    "metadata": { "order_id": "8812" }
  }'
```

Paying a saved counterparty in USDC:

```bash
curl -s -X POST $API/v1/payments \
  -H "Authorization: Bearer $KEY" \
  -H "Content-Type: application/json" \
  -H "Idempotency-Key: 9a4f7c12-58e3-4b0d-8f6a-c3e91d2b7a55" \
  -d '{"amount": 5000, "currency": "usd", "rail": "base_usdc", "counterparty": "cp_01jfz8b4c6d8e0f2g4h6j8k0mq"}'
```

Response `202`, with `ETag: "1"`:

```json
{
  "amount": 125000,
  "beneficiary": {
    "account_number": "000123456789",
    "name": "Acme Supplies LLC",
    "routing_number": "026009593",
    "type": "bank_account"
  },
  "counterparty": null,
  "created": 1796650212,
  "currency": "usd",
  "description": "Invoice 2291",
  "failure": null,
  "id": "pay_01jfz8k2m4q7r9t1v3w5x7y9za",
  "metadata": { "order_id": "8812" },
  "object": "payment",
  "rail": "fedwire",
  "rail_reference": null,
  "status": "created",
  "value_date": null
}
```

A retry with the same key and body returns the same `202` and body with `Idempotent-Replayed: true`, and again `ETag: "1"`. The body and the ETag describe the payment as it was created. Fetch the payment for its current status and version. A stored decline (such as `402` or `409`) is replayed without an `ETag`.

Insufficient funds, response `402`:

```json
{
  "error": {
    "code": "balance_insufficient",
    "message": "Your available USD balance is 500.00 USD; this payment requires 1250.00 USD.",
    "param": "amount",
    "request_id": "req_01jfz8k3n6p8q0r2s4t6v8w0xy",
    "type": "payment_error"
  }
}
```

Errors:

| HTTP | Code | When |
|---|---|---|
| 400 | `idempotency_key_required` | No key. |
| 400 | `invalid_json` | Body is not JSON. |
| 400 | `invalid_body` | Body is not a JSON object. |
| 400 | `parameter_invalid` | Bad `amount`, `currency`, `rail`, `counterparty`, `description`, `metadata` or beneficiary field; both `beneficiary` and `counterparty` given (`param`: `beneficiary`); a counterparty that cannot be paid on this rail (`param`: `rail`). |
| 400 | `parameter_missing` | Neither `beneficiary` nor `counterparty`. |
| 400 | `rail_unavailable` | The rail is not enabled on this deployment. |
| 402 | `balance_insufficient` | Not enough available balance. Stored and replayed for this key. |
| 403 | `account_frozen` | The client is frozen. |
| 404 | `resource_missing` | The counterparty does not exist. |
| 409 | `counterparty_not_payable` | The counterparty is pending review, rejected or blocked, or the inline destination matches one that is. Stored and replayed for this key. |
| 409 | `idempotency_key_reused`, `request_in_progress` | See [Idempotency](#idempotency). |

### GET /v1/payments

Lists the client's payments, newest first.

| Parameter | Meaning |
|---|---|
| `limit`, `starting_after`, `ending_before` | See [Pagination](#pagination). Cursors are `pay_` IDs. |
| `status` | Only payments in this status. Any value from [Payment lifecycle](#4-payment-lifecycle). |

```bash
curl -s "$API/v1/payments?status=manual_review&limit=5" -H "Authorization: Bearer $KEY"
```

Response `200`: a list of [Payment](#payment) objects with `url` `/v1/payments`, and a `Link` header when there are adjacent pages.

Errors:

| HTTP | Code | When |
|---|---|---|
| 400 | `parameter_invalid` | Bad `limit`, both cursors, a cursor that is not a `pay_` ID, an unknown `status`, or an unparsable query string. |

### GET /v1/payments/{id}

Returns one payment, with its version in the `ETag` header.

| Parameter | Meaning |
|---|---|
| `expand[]` | `events` to include the audit trail. |

```bash
curl -s -i "$API/v1/payments/pay_01jfz8k2m4q7r9t1v3w5x7y9za?expand[]=events" \
  -H "Authorization: Bearer $KEY"
```

Response `200`, with `ETag: "6"`:

```json
{
  "amount": 125000,
  "beneficiary": {
    "account_number": "000123456789",
    "name": "Acme Supplies LLC",
    "routing_number": "026009593",
    "type": "bank_account"
  },
  "counterparty": null,
  "created": 1796650212,
  "currency": "usd",
  "description": "Invoice 2291",
  "events": [
    { "actor": "api", "at": 1796650212, "from": null, "note": null, "to": "created" },
    { "actor": "screening", "at": 1796650213, "from": "created", "note": null, "to": "screening" },
    { "actor": "screening", "at": 1796650213, "from": "screening", "note": null, "to": "approved" },
    { "actor": "submitter", "at": 1796650214, "from": "approved", "note": null, "to": "submitting" },
    { "actor": "submitter", "at": 1796650214, "from": "submitting", "note": null, "to": "submitted" },
    { "actor": "submitter", "at": 1796650214, "from": "submitted", "note": null, "to": "completed" }
  ],
  "failure": null,
  "id": "pay_01jfz8k2m4q7r9t1v3w5x7y9za",
  "metadata": { "order_id": "8812" },
  "object": "payment",
  "rail": "fedwire",
  "rail_reference": "20261207TSRASIM1000002",
  "status": "completed",
  "value_date": "2026-12-07"
}
```

Errors: `404 resource_missing` ("No such payment."), also for an ID without the `pay_` prefix.

### POST /v1/payments/{id}/cancel

Cancels a payment that has not been handed to a rail yet. The held amount returns to `available`. Allowed from `created`, `screening` and `approved`. A payment in `manual_review` cannot be canceled, so a payment under compliance review cannot be pulled out of it. Cancelling a payment that is already `canceled` returns it unchanged with `200`.

No body. Optional `If-Match`.

```bash
curl -s -i -X POST $API/v1/payments/pay_01jfz8k2m4q7r9t1v3w5x7y9za/cancel \
  -H "Authorization: Bearer $KEY" \
  -H 'If-Match: "3"'
```

Response `200`: the [Payment](#payment) with `"status": "canceled"`, and the new `ETag`.

Errors:

| HTTP | Code | When |
|---|---|---|
| 400 | `parameter_invalid` | `If-Match` is not an ETag from this API. |
| 404 | `resource_missing` | No such payment. |
| 409 | `payment_not_cancelable` | The payment is past the point of cancelling (for example "A submitted payment can no longer be canceled: it has been handed to the rail or decided."). |
| 412 | `precondition_failed` | The payment changed since the `If-Match` version. The response has the current `ETag`. |

### GET /v1/balance

```bash
curl -s $API/v1/balance -H "Authorization: Bearer $KEY"
```

Response `200`: a [Balance](#balance).

### GET /v1/balance_transactions

Lists the ledger entries on the client's USD account, newest first. Cursors are `txn_` IDs. Takes `limit`, `starting_after` and `ending_before`.

```bash
curl -s "$API/v1/balance_transactions?limit=2" -H "Authorization: Bearer $KEY"
```

Response `200`:

```json
{
  "data": [
    {
      "amount": 125000,
      "bucket": "held",
      "created": 1796650212,
      "currency": "usd",
      "description": "hold for outbound payment",
      "id": "txn_4813",
      "journal": "jrnl_01jfz8k2m5a7b9c1d3e5f7g9hk",
      "object": "balance_transaction",
      "payment": "pay_01jfz8k2m4q7r9t1v3w5x7y9za"
    },
    {
      "amount": -125000,
      "bucket": "available",
      "created": 1796650212,
      "currency": "usd",
      "description": "hold for outbound payment",
      "id": "txn_4812",
      "journal": "jrnl_01jfz8k2m5a7b9c1d3e5f7g9hk",
      "object": "balance_transaction",
      "payment": "pay_01jfz8k2m4q7r9t1v3w5x7y9za"
    }
  ],
  "has_more": true,
  "object": "list",
  "url": "/v1/balance_transactions"
}
```

With header:

```
Link: </v1/balance_transactions?limit=2&starting_after=txn_4812>; rel="next"
```

Errors: `400 parameter_invalid` (bad `limit`, both cursors, or a cursor that is not a `txn_` ID).

### GET /v1/events

Lists the client's events, newest first. These are the same events that are sent to the client's webhook. Every event stays here even when webhook delivery fails or no webhook is set. Cursors are `evt_` IDs. Takes `limit`, `starting_after` and `ending_before`.

```bash
curl -s "$API/v1/events?limit=1" -H "Authorization: Bearer $KEY"
```

Response `200`:

```json
{
  "data": [
    {
      "created": 1796650214,
      "data": {
        "object": {
          "amount": 125000,
          "beneficiary": {
            "account_number": "000123456789",
            "name": "Acme Supplies LLC",
            "routing_number": "026009593",
            "type": "bank_account"
          },
          "counterparty": null,
          "created": 1796650212,
          "currency": "usd",
          "description": "Invoice 2291",
          "failure": null,
          "id": "pay_01jfz8k2m4q7r9t1v3w5x7y9za",
          "metadata": { "order_id": "8812" },
          "object": "payment",
          "rail": "fedwire",
          "rail_reference": "20261207TSRASIM1000002",
          "status": "completed",
          "value_date": "2026-12-07"
        }
      },
      "id": "evt_9031",
      "object": "event",
      "type": "payment.completed"
    }
  ],
  "has_more": true,
  "object": "list",
  "url": "/v1/events"
}
```

Errors: `400 parameter_invalid` (bad `limit`, both cursors, or a cursor that is not an `evt_` ID).

### GET /v1/inbound_transfers

Lists wires and USDC deposits matched to the client, newest first. Transfers that have not been matched to any client (in suspense) are not shown. Cursors are `inb_` IDs. Takes `limit`, `starting_after` and `ending_before`.

```bash
curl -s "$API/v1/inbound_transfers" -H "Authorization: Bearer $KEY"
```

Response `200`: a list of [Inbound transfer](#inbound-transfer) objects with `url` `/v1/inbound_transfers`.

Errors: `400 parameter_invalid` (bad `limit`, both cursors, or a cursor that is not an `inb_` ID).

---

## 4. Payment lifecycle

A payment's status only moves forward, along the edges listed below. Every change is one database transaction that writes the new status, the ledger journals, an audit event and an outbound event together.

### Statuses

| Status | Meaning | Where the money is |
|---|---|---|
| `created` | Accepted by the API. Waiting for screening. | Held |
| `screening` | Being checked against the sanctions list and the client's limits. | Held |
| `manual_review` | Waiting for a compliance decision. | Held |
| `approved` | Cleared to send. Waiting for the sender, or for the Fedwire window to open. | Held |
| `submitting` | About to be sent, or sent with no answer recorded yet. The intent to send is saved before the rail is called. | Held |
| `unknown` | The rail did not give a clear answer (timeout or crash). Money may or may not have moved. The service asks the rail about the message and never sends it again blindly. | Held |
| `submitted` | The rail accepted it, but it is not final yet (USDC waiting for confirmations). | In the rail's in-flight account, out of the client's balance |
| `completed` | Settled. Final. | Paid out |
| `rejected` | The rail refused it. No money moved. Final. | Returned to available |
| `canceled` | Canceled by the client before sending. Final. | Returned to available |
| `blocked` | Blocked after compliance review. Final. | Returned to available |
| `returned` | Settled, then sent back by the beneficiary's bank (a Fedwire pacs.004 return). Final. | Credited back to available |

"Held" means the amount sits in the client's `held` balance. Statuses `created`, `screening`, `manual_review`, `approved`, `submitting` and `unknown` hold funds.

### Allowed transitions

| From | To | Caused by |
|---|---|---|
| `created` | `screening` | Screening worker |
| `created` | `canceled` | Client |
| `screening` | `approved` | Screening worker (clear) |
| `screening` | `manual_review` | Screening worker (possible match, over threshold, or blocked destination) |
| `screening` | `canceled` | Client |
| `manual_review` | `approved` | Reviewer approval (two reviewers at or above the dual control amount) |
| `manual_review` | `blocked` | Reviewer |
| `approved` | `submitting` | Sender |
| `approved` | `manual_review` | Sender, when the destination was blocked after approval |
| `approved` | `canceled` | Client |
| `submitting` | `submitted` | Rail accepted |
| `submitting` | `rejected` | Rail refused |
| `submitting` | `unknown` | No clear answer from the rail |
| `submitted` | `completed` | Rail reports final settlement |
| `submitted` | `rejected` | Rail reports failure |
| `unknown` | `submitted` | Rail reports it has the payment |
| `unknown` | `completed` | Rail reports it settled |
| `unknown` | `rejected` | Rail reports it refused it |
| `completed` | `returned` | A Fedwire return arrives |

Any other change is refused (`409 invalid_state` where an API call asks for it).

### Notes by rail

- **Fedwire.** Acceptance by the Fed is final settlement, so a wire goes from `submitting` through `submitted` to `completed` in one step, and you receive both events. Wires are only sent during Fedwire operating hours (unless `TESSERA_FEDWIRE_HOURS=always_open`). A wire that misses the day's window keeps `approved` status, gets the next business day as its `value_date`, and waits.
- **USDC on Base.** The transaction is sent through the payout vault contract. The payment stays `submitted` until the transaction is final on chain (by default, a number of confirmations and the chain's "safe" block). If the transaction is dropped, it is sent again with the same message ID; the vault refuses to pay the same ID twice. If the vault refuses a payout for a reason that may clear up (the vault is paused, today's limit is used up, the vault is short of USDC) or the chain node cannot be reached, the payment moves to `unknown` and is tried again later with backoff. An amount larger than the vault's whole daily limit is `rejected`.
- **Returns.** A Fedwire return proves the wire settled. If the payment was still in `submitting`, `unknown` or `submitted` when a return arrives, the settlement is recorded first and then the return, in one transaction. Only full returns are supported.
- **Frozen clients.** An `approved` payment of a frozen client stays `approved` and is checked again about once a minute.

---

## 5. Inbound transfers

An inbound transfer has already arrived in an account the bank controls by the time it is recorded. What happens next depends on matching and screening.

| Status | Meaning | Ledger |
|---|---|---|
| `credited` | Matched to a client and clear. | Client's available balance |
| `held_for_review` | Matched, but the sender matched the sanctions list or the client is frozen. | Client's held balance |
| `suspense` | No client matches the account number or deposit address. Not visible to any client. | Suspense account |
| `released` | A reviewer released held funds, or operations assigned a suspense transfer to a client. | Client's available balance |
| `returning` | A return to the sending bank has been requested and is being sent. | Unchanged until the return settles |
| `returned` | The return settled. | Out of the bank's reserves |

A wire is matched by the account number in the message. A USDC deposit is matched by its deposit address. If the Fed refuses a return, the transfer goes back to the status it had before (`suspense` or `held_for_review`). Only Fedwire transfers can be returned.

---

## 6. Events and webhooks

Every state change writes an event in the same database transaction as the change. An event exists if and only if the change happened.

### Event types

| Type | When |
|---|---|
| `payment.created` | A payment was accepted. |
| `payment.screening` | Screening started. |
| `payment.manual_review` | The payment is waiting for compliance. |
| `payment.approved` | Cleared to send. |
| `payment.blocked` | Blocked by compliance. |
| `payment.canceled` | Canceled by the client. |
| `payment.submitting` | About to be sent to the rail. |
| `payment.submitted` | Accepted by the rail. |
| `payment.unknown` | No clear answer from the rail; being checked. |
| `payment.completed` | Settled. |
| `payment.rejected` | Refused by the rail. |
| `payment.returned` | Sent back after settlement. |
| `inbound_transfer.credited` | Money arrived and was credited. |
| `inbound_transfer.held_for_review` | Money arrived and is held. |
| `inbound_transfer.released` | Held or unmatched money was released to the client. |
| `inbound_transfer.returning` | A return was requested. |
| `inbound_transfer.returned` | The return settled. |
| `inbound_transfer.suspense` | Written for unmatched transfers, which belong to no client, so no client receives it. |
| `counterparty.active` | A counterparty was saved clear or activated, or an active one was unblocked. |
| `counterparty.pending_review` | A new counterparty needs a compliance decision, or one still pending review was unblocked. |
| `counterparty.rejected` | Compliance rejected a counterparty, or a rejected one was unblocked. |
| `counterparty.blocked` | Compliance blocked a counterparty, or changed the status of one that is blocked. |
| `account.frozen` | The client's account was frozen. |
| `account.unfrozen` | The client's account was unfrozen. |

A payment event is written for every status change, so the `payment.*` types match the statuses. A counterparty event is written for every decision that changes the counterparty. Its type is `counterparty.blocked` while the counterparty is blocked, and `counterparty.<status>` otherwise. Account events are written only when the frozen flag actually changes.

### Payload

A webhook delivery is a `POST` with `Content-Type: application/json`. The body is the event:

```json
{
  "id": "evt_9031",
  "object": "event",
  "type": "payment.completed",
  "created": 1796650214,
  "data": {
    "object": {
      "amount": 125000,
      "beneficiary": {
        "account_number": "000123456789",
        "name": "Acme Supplies LLC",
        "routing_number": "026009593",
        "type": "bank_account"
      },
      "counterparty": null,
      "created": 1796650212,
      "currency": "usd",
      "description": "Invoice 2291",
      "failure": null,
      "id": "pay_01jfz8k2m4q7r9t1v3w5x7y9za",
      "metadata": { "order_id": "8812" },
      "object": "payment",
      "rail": "fedwire",
      "rail_reference": "20261207TSRASIM1000002",
      "status": "completed",
      "value_date": "2026-12-07"
    }
  }
}
```

The top-level keys of a webhook body come in the order shown (`id`, `object`, `type`, `created`, `data`). Keys inside `data.object` are alphabetical. `data.object` is a snapshot of the object right after the change: a [Payment](#payment) (without `events` or `approvals`), an [Inbound transfer](#inbound-transfer), a [Counterparty](#counterparty), or for `account.*` events:

```json
{ "frozen": true, "id": "acct_01jfz7c3d5e7f9g1h3j5k7m9np", "object": "account" }
```

### Headers

Deliveries are signed following the Standard Webhooks specification.

| Header | Value |
|---|---|
| `webhook-id` | The event ID (`evt_...`). It stays the same across retries. Use it to drop duplicates. |
| `webhook-timestamp` | Unix seconds when this attempt was signed. |
| `webhook-signature` | `v1,` followed by the base64 HMAC-SHA256 signature. May hold several space-separated signatures. |

### Verifying a delivery

The client's webhook secret looks like `whsec_` followed by base64. It is returned once, when the client is created.

1. Take the part after `whsec_` and base64-decode it. That is the HMAC key.
2. Build the signed content: `{webhook-id}.{webhook-timestamp}.{raw body}`. Use the raw body bytes exactly as received, before any JSON parsing.
3. Compute HMAC-SHA256 (a keyed hash) over it and base64-encode the result.
4. Split `webhook-signature` on spaces. Accept the delivery if any entry equals `v1,<your result>`. Compare in constant time.
5. Reject the delivery if `webhook-timestamp` is more than 300 seconds away from your clock. This stops old deliveries from being replayed.

Python, standard library only:

```python
import base64, hashlib, hmac, time

TOLERANCE_SECS = 300

def verify(secret: str, headers: dict, body: bytes) -> bool:
    msg_id = headers["webhook-id"]
    ts = int(headers["webhook-timestamp"])
    if abs(time.time() - ts) > TOLERANCE_SECS:
        return False
    key = base64.b64decode(secret.removeprefix("whsec_"))
    signed = f"{msg_id}.{ts}.".encode() + body
    expected = base64.b64encode(hmac.new(key, signed, hashlib.sha256).digest()).decode()
    for sig in headers["webhook-signature"].split(" "):
        version, _, value = sig.partition(",")
        if version == "v1" and hmac.compare_digest(value, expected):
            return True
    return False
```

### Delivery and retries

- Delivery is at least once. The same event can arrive more than once; drop duplicates by `webhook-id`.
- Order is not guaranteed. Up to 8 deliveries run at a time. Use the `status` in `data.object` and `created` to put things in order.
- Any `2xx` response counts as delivered. Anything else, a timeout (3 seconds to connect, 10 seconds in total) or a connection error counts as a failure.
- Redirects are not followed.
- After a failure, the next attempt waits about 2^n seconds after the nth attempt, capped at 300 seconds, plus up to 50% random extra.
- After 15 failed attempts, delivery of that event stops for good. Over these 15 attempts the retries cover roughly 40 to 60 minutes. The event is still available from `GET /v1/events`.
- If the client has no webhook URL, events are not sent and are only available from `GET /v1/events`.

### Webhook URL rules

A client's webhook URL is set when operations staff create the client (`POST /internal/clients`). There is no endpoint to change it later.

- At most 2048 characters.
- It must use `https`.
- Its host must resolve only to public IP addresses. Private, loopback, link-local, carrier-grade NAT (`100.64.0.0/10`), benchmarking (`198.18.0.0/15`), documentation, multicast, unspecified and reserved (`240.0.0.0/4` and above) IPv4 addresses are refused, as are IPv6 loopback, unique local (`fc00::/7`), link-local (`fe80::/10`), documentation and multicast addresses, and IPv4-mapped forms of the IPv4 ranges above.
- The check runs when the URL is registered and again before every delivery, because a DNS name can be changed to point somewhere else later. A delivery that fails the check counts as a failed attempt.

These rules stop a client from pointing its webhook at the bank's own internal services. `TESSERA_ALLOW_PRIVATE_WEBHOOKS=on` turns the address check off and allows `http`. It is only for local demos and tests.

---

## 7. Operations API (`/internal`)

These endpoints are for operations staff, compliance reviewers, the Fedwire connection and monitoring. They should not be reachable from the public internet.

```bash
API=http://127.0.0.1:8080
ADMIN=...      # TESSERA_ADMIN_TOKEN
REVIEWER=...   # a reviewer token, or the admin token in demo mode
FED=...        # TESSERA_FED_TOKEN, or the admin token if unset
```

### Reviewer tokens and dual control

Compliance decisions accept a "reviewer" token.

- **With `TESSERA_REVIEWER_TOKENS` set** (production): the request must carry one of those tokens. The admin token is not accepted. The reviewer's name comes from the token, and any `reviewer` field in the body is ignored. One person therefore cannot act as two reviewers. The entries are checked when the service starts (see [Environment variables](#8-environment-variables)), and a bad entry stops startup, so a typo cannot silently put the service in demo mode.
- **Without it** (demo mode, allowed only with `TESSERA_DEMO_REVIEWERS=on` or `TESSERA_DASHBOARD=on`; otherwise the service refuses to start): the admin token is used, and the body must include `"reviewer": "<name>"` (1 to 200 characters, no control characters). A missing name returns `400 parameter_missing` with `param` `reviewer`. In this mode one person holding the admin token can sign as two different reviewers, so dual control is not enforced in practice.

Dual control means an action needs two different people. The amount is `TESSERA_DUAL_CONTROL_CENTS` (default 5,000,000 cents, which is $50,000).

| Action | Reviewers needed |
|---|---|
| Approve a payment in manual review | 1 below the amount, 2 different reviewers at or above it |
| Block a payment | 1 |
| Release held inbound funds | 1 below the amount, 2 at or above it |
| Assign a suspense transfer to a client | 1 below the amount, 2 at or above it, and both must name the same client |
| Return an inbound transfer | 1 |
| Counterparty decisions | 1 |
| Freeze, unfreeze, rotate key | 1 |

Until enough reviewers have approved, the object keeps its status and the approval is recorded in `approvals`. Repeating an approval by the same reviewer does not count twice.

Only approvals for the same action count toward each other. An `assign` approval does not count toward a `release`, for example. For payments, only approvals from the current review round count. A payment that comes back to `manual_review` from another status starts a new round, and approvals given in an earlier round do not carry over: the payment needs its full number of approvals again.

### Summary

| Method | Path | Token | Purpose |
|---|---|---|---|
| POST | `/internal/clients` | admin | Create a client. Requires `Idempotency-Key`. |
| POST | `/internal/clients/{id}/freeze` | reviewer | Freeze a client. |
| POST | `/internal/clients/{id}/unfreeze` | reviewer | Unfreeze a client. |
| POST | `/internal/clients/{id}/rotate_key` | reviewer | Replace a client's secret key. |
| GET | `/internal/review_queue` | admin | Payments and inbound transfers waiting for a person. |
| POST | `/internal/payments/{id}/review` | reviewer | Approve or block a payment in manual review. |
| POST | `/internal/inbound/{id}/release` | reviewer | Release held inbound funds. |
| POST | `/internal/inbound/{id}/assign` | reviewer | Assign a suspense transfer to a client. |
| POST | `/internal/inbound/{id}/return` | reviewer | Send an inbound wire back. |
| POST | `/internal/counterparties/{id}/{action}` | reviewer | Activate, reject, block or unblock a counterparty. |
| POST | `/internal/fedwire/inbound` | Fed connection | Deliver an incoming wire (pacs.008). |
| POST | `/internal/fedwire/returns` | Fed connection | Deliver a return of one of our wires (pacs.004). |
| POST | `/internal/deposit_addresses` | admin | Add USDC deposit addresses to the pool. |
| POST | `/internal/treasury/usdc` | admin | Record USDC placed in the payout vault. Requires `Idempotency-Key`. |
| GET | `/internal/invariants` | admin | Run the ledger invariant checks. |
| GET | `/internal/reconciliation` | admin | Reconcile the ledger against the Fed statement and the chain. |
| GET | `/internal/metrics` | metrics | Prometheus metrics. |
| GET | `/internal/status` | admin | Health of each dependency. |
| POST | `/internal/demo/fed/{action}` | admin | Demo only. Drive the Fedwire simulator. |
| POST | `/internal/demo/chain/deposit` | admin | Demo only. Send test USDC to a client's deposit address. |
| GET | `/internal/demo/chain/tx/{hash}` | admin | Demo only. Look up a chain transaction. |
| GET | `/internal/demo/chain/activity` | admin | Demo only. Recent USDC payouts and deposits, and who owns the vault. |
| GET | `/dashboard` | none for the page | Demo only. The dashboard page. |

A wrong or missing token returns `401 invalid_token`. Unless noted, errors for an unknown ID are `404 resource_missing`, and errors from a business rule are `400 invalid_request` with a message that explains the rule.

The bodies of freeze, unfreeze, rotate key, review, release, assign and return must be JSON objects. Send `{}` when there is nothing to put in it; an empty body returns `400 invalid_body`. Counterparty decisions are the exception: their body may be left out.

### POST /internal/clients

Creates a client: a ledger account, a 10-digit account number, a secret key and a webhook signing secret. Requires `Idempotency-Key`. Keys are shared by all operations callers.

| Parameter | Required | Meaning |
|---|---|---|
| `name` | yes | 1 to 140 characters, no control characters. |
| `webhook_url` | no | See [Webhook URL rules](#webhook-url-rules). |
| `review_threshold` | no | Positive integer, cents. Payments above it go to manual review. Default 10,000,000 ($100,000). |

```bash
curl -s -X POST $API/internal/clients \
  -H "Authorization: Bearer $ADMIN" \
  -H "Content-Type: application/json" \
  -H "Idempotency-Key: 3d9b6f20-1e4a-4c8b-a5f7-8e2d0c6b9a13" \
  -d '{"name": "Northwind Traders", "webhook_url": "https://hooks.northwind.example/tessera"}'
```

Response `201`, with `Cache-Control: no-store`:

```json
{
  "account_number": "4821937065",
  "api_key": "sk_test_Q7mX2pL9vR4tK8nB3cW6yH1dF5gJ0sZa",
  "id": "acct_01jfz7c3d5e7f9g1h3j5k7m9np",
  "name": "Northwind Traders",
  "object": "client",
  "routing_number": "021000021",
  "webhook_secret": "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSwXbYcZdEeFfA="
}
```

`api_key` and `webhook_secret` are shown only in this response. A replay with the same key returns `201` with `Idempotent-Replayed: true`, `"api_key": null`, `"webhook_secret": null` and `"note": "secrets are shown only in the first response"`.

Errors: `400 idempotency_key_required`, `400 invalid_json`, `400 invalid_body` (missing `name` or wrong types), `400 parameter_invalid` (`review_threshold` not positive, `webhook_url` too long or not allowed), `400 invalid_request` (bad `name`), `409 idempotency_key_reused`, `409 request_in_progress`.

### POST /internal/clients/{id}/freeze and /unfreeze

Freezes or unfreezes a client. A frozen client cannot create payments (`403 account_frozen`), its approved payments are not sent, and new incoming funds are held for review. Writes `account.frozen` or `account.unfrozen`, and records who did it and why.

Freezing a client that is already frozen, or unfreezing one that is not, changes nothing: no action is recorded, no event is written, and the stored reason stays as it was. The response is the same as for a change.

| Parameter | Meaning |
|---|---|
| `reviewer` | Demo mode only. The reviewer's name. |
| `reason` | Optional. Default `compliance`. |

```bash
curl -s -X POST $API/internal/clients/acct_01jfz7c3d5e7f9g1h3j5k7m9np/freeze \
  -H "Authorization: Bearer $REVIEWER" \
  -H "Content-Type: application/json" \
  -d '{"reason": "law enforcement request"}'
```

Response `200`:

```json
{ "frozen": true, "id": "acct_01jfz7c3d5e7f9g1h3j5k7m9np", "object": "account" }
```

Errors: `400 invalid_body`, `400 parameter_missing` (`reviewer`, demo mode), `404 resource_missing`.

### POST /internal/clients/{id}/rotate_key

Replaces a client's secret key, for example after a leak. The old key stops working at once. Every call makes a new key.

| Parameter | Meaning |
|---|---|
| `reviewer` | Demo mode only. |

```bash
curl -s -X POST $API/internal/clients/acct_01jfz7c3d5e7f9g1h3j5k7m9np/rotate_key \
  -H "Authorization: Bearer $REVIEWER" -H "Content-Type: application/json" -d '{}'
```

Response `200`, with `Cache-Control: no-store`:

```json
{ "api_key": "sk_test_Vb8Nq3Ws6Ze1Rt4Yu7Ip0Oa2Sd5Fg9Hj", "id": "acct_01jfz7c3d5e7f9g1h3j5k7m9np", "object": "api_key" }
```

Errors: `400 invalid_body`, `400 parameter_missing`, `404 resource_missing`.

### GET /internal/review_queue

Returns up to 100 payments in `manual_review` (oldest first, with full events and approvals) and every inbound transfer in `suspense`, `held_for_review` or `returning`. Payment events here include screening and reviewer notes.

```bash
curl -s $API/internal/review_queue -H "Authorization: Bearer $ADMIN"
```

Response `200`:

```json
{
  "inbound_transfers": [
    {
      "amount": 900000,
      "beneficiary_ref": "9999999999",
      "client": null,
      "created": 1796652000,
      "currency": "usd",
      "id": "inb_01jfza3c5e7g9j1k3m5n7p9r1s",
      "object": "inbound_transfer",
      "originator_name": "Initech Holdings",
      "rail": "fedwire",
      "rail_message_id": "20261207QMGFT01500007",
      "return_reason": null,
      "return_reference": null,
      "screening_note": null,
      "status": "suspense"
    }
  ],
  "payments": [
    {
      "amount": 6000000,
      "approvals": [],
      "beneficiary": { "account_number": "55501", "name": "Acme Supplies LLC", "routing_number": "026009593", "type": "bank_account" },
      "counterparty": null,
      "created": 1796651500,
      "currency": "usd",
      "description": null,
      "events": [
        { "actor": "api", "at": 1796651500, "from": null, "note": null, "to": "created" },
        { "actor": "screening", "at": 1796651501, "from": "created", "note": null, "to": "screening" },
        { "actor": "screening", "at": 1796651501, "from": "screening", "note": "amount 6000000 exceeds review threshold 5000000", "to": "manual_review" }
      ],
      "failure": null,
      "id": "pay_01jfz9w3x5y7z9a1b3c5d7e9fg",
      "metadata": {},
      "object": "payment",
      "rail": "fedwire",
      "rail_reference": null,
      "status": "manual_review",
      "value_date": null
    }
  ]
}
```

### POST /internal/payments/{id}/review

Approves or blocks a payment in `manual_review`. Block takes one reviewer and records failure code `compliance_block`. Approve takes one reviewer, or two different reviewers at or above the dual control amount. Only approvals from the current review round count (see [Reviewer tokens and dual control](#reviewer-tokens-and-dual-control)). After the first of two approvals, the payment stays in `manual_review`, its version goes up, and an audit event says another reviewer must approve. On approval of a Fedwire payment, its `value_date` is set.

Repeating a decision that already took effect returns the payment unchanged. A reviewer who repeats an approval while the payment still waits for a second reviewer is not counted twice, but the request writes another audit event and raises the version again. Optional `If-Match`.

| Parameter | Required | Meaning |
|---|---|---|
| `decision` | yes | `approve` or `block`. |
| `reviewer` | demo mode | The reviewer's name. |
| `note` | no | Stored in the audit trail. Never shown to the client. |

```bash
curl -s -i -X POST $API/internal/payments/pay_01jfz9w3x5y7z9a1b3c5d7e9fg/review \
  -H "Authorization: Bearer $REVIEWER" \
  -H "Content-Type: application/json" \
  -H 'If-Match: "3"' \
  -d '{"decision": "approve", "note": "invoice checked against contract"}'
```

Response `200`, with `ETag`: the [Payment](#payment) with `approvals`. After the first of two approvals:

```json
{
  "amount": 6000000,
  "approvals": [
    { "action": "approve", "at": 1796652100, "note": "invoice checked against contract", "reviewer": "maria", "round": 1 }
  ],
  "beneficiary": { "account_number": "55501", "name": "Acme Supplies LLC", "routing_number": "026009593", "type": "bank_account" },
  "counterparty": null,
  "created": 1796651500,
  "currency": "usd",
  "description": null,
  "failure": null,
  "id": "pay_01jfz9w3x5y7z9a1b3c5d7e9fg",
  "metadata": {},
  "object": "payment",
  "rail": "fedwire",
  "rail_reference": null,
  "status": "manual_review",
  "value_date": null
}
```

Errors:

| HTTP | Code | When |
|---|---|---|
| 400 | `invalid_body` | Missing `decision` or not a JSON object. |
| 400 | `parameter_invalid` | `decision` is not `approve` or `block`, or a bad `If-Match`. |
| 400 | `parameter_missing` | No `reviewer` in demo mode. |
| 404 | `resource_missing` | "No such payment.", also for an ID without the `pay_` prefix. |
| 409 | `invalid_state` | The payment is not in `manual_review` and this decision did not already take effect. |
| 412 | `precondition_failed` | The payment changed since the `If-Match` version. |

### POST /internal/inbound/{id}/release

Releases a `held_for_review` transfer to the client's available balance. Needs two reviewers at or above the dual control amount. Only `release` approvals count. A repeat by a reviewer who already approved a released transfer returns it unchanged.

```bash
curl -s -X POST $API/internal/inbound/inb_01jfz9r2s4t6v8w0x2y4z6a8bc/release \
  -H "Authorization: Bearer $REVIEWER" -H "Content-Type: application/json" -d '{}'
```

Response `200`: the inbound transfer (operations view) with `approvals`, and `"status": "released"` once enough reviewers have approved.

Errors: `400 parameter_missing`, `400 invalid_request` (not held for review), `404 resource_missing`.

### POST /internal/inbound/{id}/assign

Matches a `suspense` transfer to a client. Needs two reviewers naming the same client at or above the dual control amount. The funds go to the client's available balance (`released`), or to held (`held_for_review`) if the client is frozen. Repeating the same assignment returns the transfer. Each reviewer's first choice of client is the one that counts: if the same reviewer sends `assign` again naming a different client, the new choice is not recorded.

| Parameter | Required | Meaning |
|---|---|---|
| `client` | yes | An `acct_` ID. |
| `reviewer` | demo mode | The reviewer's name. |

```bash
curl -s -X POST $API/internal/inbound/inb_01jfza3c5e7g9j1k3m5n7p9r1s/assign \
  -H "Authorization: Bearer $REVIEWER" \
  -H "Content-Type: application/json" \
  -d '{"client": "acct_01jfz7c3d5e7f9g1h3j5k7m9np"}'
```

Response `200`: the inbound transfer (operations view).

Errors: `400 parameter_missing` (`client` missing or not an `acct_` ID, or `reviewer`), `400 invalid_request` (not in suspense), `404 resource_missing` (no such transfer or client).

### POST /internal/inbound/{id}/return

Decides to send a `suspense` or `held_for_review` Fedwire transfer back to the sending bank. The transfer moves to `returning`. A background worker sends the return (pacs.004, the ISO 20022 payment return message) and asks the Fed first, so a return is never sent twice. The money stays where it is until the return settles. Repeating the request returns the transfer.

| Parameter | Meaning |
|---|---|
| `reason` | Optional. Default `returned to sender`. Control characters are removed and it is cut to 105 characters. |
| `reviewer` | Demo mode only. |

```bash
curl -s -X POST $API/internal/inbound/inb_01jfza3c5e7g9j1k3m5n7p9r1s/return \
  -H "Authorization: Bearer $REVIEWER" \
  -H "Content-Type: application/json" \
  -d '{"reason": "no account with this number"}'
```

Response `200`: the inbound transfer (operations view) with `"status": "returning"`. `return_reason` is the internal reason, and `approvals` records who asked for the return (action `return`). The message to the sending bank carries only the neutral ISO 20022 reason code `MS03` (reason not specified) and a plain note, never the internal reason or the reviewer's name.

Errors: `400 parameter_missing`, `400 invalid_request` (wrong status, or a USDC deposit), `404 resource_missing`.

### POST /internal/counterparties/{id}/{action}

A compliance decision on a counterparty. The body is optional. When present it must be a JSON object.

| Parameter | Meaning |
|---|---|
| `reviewer` | Demo mode only. The reviewer's name. Required in demo mode, so send a body there. With reviewer tokens, the name comes from the token. |

| Action | Effect |
|---|---|
| `activate` | `pending_review` to `active`. |
| `reject` | `pending_review` to `rejected`. |
| `block` | Sets `blocked` to `true`. Works in any status. |
| `unblock` | Sets `blocked` to `false`. |

Each decision that changes the counterparty is recorded with the action and the reviewer's name, and writes a `counterparty.*` event (see [Event types](#event-types)). Repeating a decision that already holds (`block` on a blocked counterparty, `unblock` on an unblocked one, `activate` on an active one, `reject` on a rejected one) returns the counterparty unchanged. Nothing is recorded and no event is written.

With a reviewer token:

```bash
curl -s -X POST $API/internal/counterparties/cp_01jfz8a1b2c3d4e5f6g7h8j9kq/block \
  -H "Authorization: Bearer $REVIEWER"
```

In demo mode, with the admin token:

```bash
curl -s -X POST $API/internal/counterparties/cp_01jfz8a1b2c3d4e5f6g7h8j9kq/block \
  -H "Authorization: Bearer $ADMIN" \
  -H "Content-Type: application/json" \
  -d '{"reviewer": "maria"}'
```

Response `200`: the [Counterparty](#counterparty).

Errors: `400 invalid_body` (a body that is not a JSON object), `400 parameter_missing` (`reviewer`, demo mode), `400 invalid_request` (unknown action, or activate/reject on a counterparty that is neither pending review nor already in the requested status), `404 resource_missing`.

### POST /internal/fedwire/inbound

The Fedwire connection delivers an incoming customer wire as a pacs.008 message (the ISO 20022 customer credit transfer). The money has already settled into the bank's Fed account; this records whose it is. The body is the XML document. Uses the Fed connection token.

Checks:

- the amount is positive and the currency is `USD`;
- `CdtrAgt` (the receiving bank) is this bank's routing number (`TESSERA_ROUTING`, default `021000021`);
- `MsgId` (used as the IMAD) is 1 to 64 characters; debtor and creditor names at most 140; creditor account at most 34.

The wire is matched to a client by `CdtrAcct`. The sender's name (`Dbtr`) is screened. A wire with an IMAD that was already recorded returns the existing record with `"duplicate": true`. The same IMAD with a different amount or account number is refused.

```bash
curl -s -X POST $API/internal/fedwire/inbound \
  -H "Authorization: Bearer $FED" \
  -H "Content-Type: application/xml" \
  --data-binary @- <<'XML'
<Document xmlns="urn:iso:std:iso:20022:tech:xsd:pacs.008.001.08">
  <FIToFICstmrCdtTrf>
    <GrpHdr>
      <MsgId>20261207QMGFT01500001</MsgId>
      <CreDtTm>2026-12-07T15:10:00Z</CreDtTm>
      <NbOfTxs>1</NbOfTxs>
      <SttlmInf><SttlmMtd>CLRG</SttlmMtd></SttlmInf>
    </GrpHdr>
    <CdtTrfTxInf>
      <PmtId>
        <InstrId>GLX-77120</InstrId>
        <EndToEndId>GLX-77120</EndToEndId>
        <UETR>8a5e1f3c-2b7d-4e90-a6c4-d1f2e3b4c5a6</UETR>
      </PmtId>
      <IntrBkSttlmAmt Ccy="USD">2500.00</IntrBkSttlmAmt>
      <IntrBkSttlmDt>2026-12-07</IntrBkSttlmDt>
      <ChrgBr>SLEV</ChrgBr>
      <InstgAgt><FinInstnId><ClrSysMmbId><MmbId>026009593</MmbId></ClrSysMmbId></FinInstnId></InstgAgt>
      <InstdAgt><FinInstnId><ClrSysMmbId><MmbId>021000021</MmbId></ClrSysMmbId></FinInstnId></InstdAgt>
      <Dbtr><Nm>Globex Corporation</Nm></Dbtr>
      <DbtrAgt><FinInstnId><ClrSysMmbId><MmbId>026009593</MmbId></ClrSysMmbId></FinInstnId></DbtrAgt>
      <CdtrAgt><FinInstnId><ClrSysMmbId><MmbId>021000021</MmbId></ClrSysMmbId></FinInstnId></CdtrAgt>
      <Cdtr><Nm>Northwind Traders</Nm></Cdtr>
      <CdtrAcct><Id><Othr><Id>4821937065</Id></Othr></Id></CdtrAcct>
    </CdtTrfTxInf>
  </FIToFICstmrCdtTrf>
</Document>
XML
```

Response `200`:

```json
{
  "duplicate": false,
  "inbound_transfer": {
    "amount": 250000,
    "beneficiary_ref": "4821937065",
    "client": "acct_01jfz7c3d5e7f9g1h3j5k7m9np",
    "created": 1796651000,
    "currency": "usd",
    "id": "inb_01jfz9r2s4t6v8w0x2y4z6a8bc",
    "object": "inbound_transfer",
    "originator_name": "Globex Corporation",
    "rail": "fedwire",
    "rail_message_id": "20261207QMGFT01500001",
    "return_reason": null,
    "return_reference": null,
    "screening_note": null,
    "status": "credited"
  }
}
```

Errors: `400 invalid_body` (not UTF-8), `400 invalid_message` (unparsable XML, bad amount, not USD, wrong receiving bank, a field too long; `param` names the element), `400 invalid_request` (IMAD reused with different contents).

### POST /internal/fedwire/returns

The Fedwire connection delivers a return of one of our settled wires as a pacs.004 message. `OrgnlInstrId` must be our original message ID (`msg_` plus the payment ID). `RtrId` is the return's own reference and is used to drop repeat deliveries. Only full returns of Fedwire payments are accepted. The payment moves to `returned` (recording settlement first if needed), the amount goes back to the client's available balance, and `failure` is set with code `returned` and the reason code and text from `RtrRsnInf`.

```bash
curl -s -X POST $API/internal/fedwire/returns \
  -H "Authorization: Bearer $FED" \
  -H "Content-Type: application/xml" \
  --data-binary @- <<'XML'
<Document xmlns="urn:iso:std:iso:20022:tech:xsd:pacs.004.001.09">
  <PmtRtr>
    <GrpHdr>
      <MsgId>20261208QMGFT01500044</MsgId>
      <CreDtTm>2026-12-08T14:00:00Z</CreDtTm>
      <NbOfTxs>1</NbOfTxs>
      <SttlmInf><SttlmMtd>CLRG</SttlmMtd></SttlmInf>
    </GrpHdr>
    <TxInf>
      <RtrId>20261208QMGFT01500044</RtrId>
      <OrgnlInstrId>msg_pay_01jfz8k2m4q7r9t1v3w5x7y9za</OrgnlInstrId>
      <RtrdIntrBkSttlmAmt Ccy="USD">1250.00</RtrdIntrBkSttlmAmt>
      <IntrBkSttlmDt>2026-12-08</IntrBkSttlmDt>
      <RtrRsnInf><Rsn><Cd>AC03</Cd></Rsn><AddtlInf>invalid creditor account number</AddtlInf></RtrRsnInf>
    </TxInf>
  </PmtRtr>
</Document>
XML
```

Response `200`:

```json
{
  "duplicate": false,
  "payment": {
    "amount": 125000,
    "beneficiary": { "account_number": "000123456789", "name": "Acme Supplies LLC", "routing_number": "026009593", "type": "bank_account" },
    "counterparty": null,
    "created": 1796650212,
    "currency": "usd",
    "description": "Invoice 2291",
    "failure": { "code": "returned", "message": "AC03: invalid creditor account number" },
    "id": "pay_01jfz8k2m4q7r9t1v3w5x7y9za",
    "metadata": { "order_id": "8812" },
    "object": "payment",
    "rail": "fedwire",
    "rail_reference": "20261207TSRASIM1000002",
    "return_reference": "20261208QMGFT01500044",
    "status": "returned",
    "value_date": "2026-12-07"
  }
}
```

Errors: `400 invalid_body`, `400 invalid_message` (unparsable, not USD, field too long), `400 invalid_request` (not a Fedwire payment, payment not sent, amount does not match), `404 resource_missing` (no payment with that message ID).

### POST /internal/deposit_addresses

Adds USDC deposit addresses (generated by the custody system) to the pool that `POST /v1/deposit_address` hands out. At most 10,000 per call. Addresses are stored in lowercase. Existing ones are skipped.

```bash
curl -s -X POST $API/internal/deposit_addresses \
  -H "Authorization: Bearer $ADMIN" -H "Content-Type: application/json" \
  -d '{"addresses": ["0x5a0b54d5dc17e0aadc383d2db43b0a0d3e029c4c", "0x8e2f61c07a3b9d4e5f60718293a4b5c6d7e8f901"]}'
```

Response `200`: `{"added": 2}`.

Errors: `400 invalid_body`, `400 parameter_invalid` (more than 10,000), `400 invalid_request` (an entry is not a 0x address; nothing is added).

### POST /internal/treasury/usdc

Records USDC placed in the payout vault as the treasury's opening float. Requires `Idempotency-Key`, so a retried call does not record the float twice. Record the amount that is really in the vault, or reconciliation will report a break.

With the USDC rail enabled, the call first reads the vault on chain. The first time float is recorded for a vault, the vault's lifetime payout counter (`totalPaid`) is saved as a baseline. Reconciliation subtracts this baseline, so payouts the vault made before this ledger started (for example from an earlier test run with another database) are not counted as breaks. Later calls read the vault too, but keep the first baseline. If the vault cannot be read, the call returns `503 chain_unavailable`, records nothing, and can be retried with the same `Idempotency-Key`.

| Parameter | Required | Meaning |
|---|---|---|
| `units` | yes | Positive integer, USDC base units (6 decimals). |
| `note` | no | Default `opening float`. |

```bash
curl -s -X POST $API/internal/treasury/usdc \
  -H "Authorization: Bearer $ADMIN" -H "Content-Type: application/json" \
  -H "Idempotency-Key: c2e8a4f1-7b3d-4a96-8d05-1f6e9b2c7a30" \
  -d '{"units": 1000000000, "note": "initial vault deposit"}'
```

Response `200`: `{"funded_units": 1000000000}`.

Errors: `400 idempotency_key_required`, `400 invalid_json`, `400 invalid_body`, `400 invalid_request` (units not positive), `409 idempotency_key_reused`, `409 request_in_progress`, `503 chain_unavailable` (the vault could not be read; this check runs before `units` is checked).

### GET /internal/invariants

Runs the ledger invariant checks (for example, that every journal balances and cached balances match the entries).

```bash
curl -s $API/internal/invariants -H "Authorization: Bearer $ADMIN"
```

Response `200`: `{"healthy": true, "violations": []}`. Each violation is a sentence describing what is wrong.

### GET /internal/reconciliation

Compares the ledger with the Fed statement and, if USDC is enabled, with the vault and deposit addresses on chain.

Response `200`:

```json
{
  "breaks": [],
  "fedwire": {
    "ledger_reserves": 1250000,
    "matched_credits": 3,
    "matched_debits": 5,
    "statement_credits": 750000,
    "statement_debits": 500000
  },
  "healthy": true,
  "timing_items": [],
  "unavailable": [],
  "usdc": null
}
```

| Field | Meaning |
|---|---|
| `breaks` | Differences that need investigation. |
| `timing_items` | Differences expected to clear on their own (for example, a payment in flight). |
| `unavailable` | Checks that could not run, for example because the chain RPC was rate limited. These are not breaks, but the report is incomplete. Run it again later. |
| `healthy` | `true` when `breaks` is empty. It says nothing about `unavailable`, so check both. |
| `fedwire` | Totals from the Fed statement and the ledger. A Fed statement that cannot be fetched is reported as a break. |
| `usdc` | `null` unless USDC is enabled. Also `null` when the vault itself could not be read (that check is then listed in `unavailable`). |

With USDC enabled, `usdc` has:

| Field | Meaning |
|---|---|
| `vault_balance_units` | The vault's USDC balance on chain. |
| `vault_total_paid_units` | The vault's lifetime `totalPaid` counter. |
| `vault_baseline_paid_units` | The `totalPaid` value saved when float was first recorded with `POST /internal/treasury/usdc` (`0` if never recorded). Only `vault_total_paid_units` minus this baseline is compared with the ledger. |
| `ledger_treasury_units` | The ledger's USDC treasury balance. |
| `ledger_completed_units` | Settled USDC payouts in the ledger. |
| `ledger_deposit_units` | USDC deposits credited in the ledger. |
| `deposit_addresses_units` | USDC held at the assigned deposit addresses, on chain. An address whose balance could not be read is left out and listed in `unavailable`. |
| `operator_has_code` | Whether the operator account has code attached (for example an EIP-7702 delegation). If so, that is a break: pause the vault. |

All unit amounts are USDC base units. The ones read from the chain are strings.

### GET /internal/metrics

Prometheus text format (`Content-Type: text/plain; version=0.0.4`). Accepts the metrics token or the admin token.

```bash
curl -s $API/internal/metrics -H "Authorization: Bearer $METRICS_TOKEN"
```

Metrics: `tessera_payments`, `tessera_in_doubt_oldest_seconds`, `tessera_manual_review_oldest_seconds`, `tessera_outbox_undelivered`, `tessera_outbox_oldest_undelivered_seconds`, `tessera_in_flight_cents`, `tessera_inbound_needing_action`, `tessera_invariant_violations`, `tessera_http_requests_total`.

### GET /internal/status

Reports whether each dependency is reachable. Available whether or not the dashboard is on.

Response `200`:

```json
{
  "chain": { "enabled": false },
  "database": true,
  "dual_control_cents": 5000000,
  "explorer_url": null,
  "fedwire": true,
  "invariants": { "healthy": true, "violations": [] }
}
```

With USDC enabled and the node reachable, `chain` has `enabled`, `reachable`, `block`, `operator`, `vault`, `token` and `demo_funder`. If the node cannot be reached, `chain` is `{"enabled": true, "reachable": false}`. `demo_funder` is `null`, or (with the dashboard on and a demo wallet set) an object with the wallet's `address` and `deposit_cents`, the amount the dashboard's test deposit button sends.

A reachable `chain` result is cached for 10 seconds and shared by all callers, so `block` can be up to 10 seconds old. An unreachable result is not cached: the next call asks the node again.

`explorer_url` is the block explorer the dashboard links to. `TESSERA_EXPLORER_URL` sets it. If that is unset, the service asks the node for its chain ID at startup and picks `https://sepolia.basescan.org` for 84532 (Base Sepolia) or `https://basescan.org` for 8453 (Base). For any other chain, or without USDC, or if the node did not answer at startup, it is `null`.

### Demo endpoints

These exist only when the service starts with `TESSERA_DASHBOARD=on`. Otherwise they return `404 resource_missing` ("The dashboard is turned off. Start Tessera with TESSERA_DASHBOARD=on."). They are for local demos and must not be turned on in production. All need the admin token, except the page itself.

**GET /dashboard.** The dashboard page (HTML). It contains no data. The page asks for the admin token and calls the normal API. It is served with `Cache-Control: no-store` and a `Content-Security-Policy` that only lets it connect to this server.

**POST /internal/demo/fed/{action}.** Forwards the JSON body to the Fedwire simulator at `/fedwire/admin/{action}` and returns the simulator's status and JSON. `action` is `inbound` (send a wire in), `faults` (change the simulator's fault settings) or `return_outbound` (have a beneficiary bank return a wire). Other actions return `404`. Returns `502 simulator_unreachable` if the simulator does not answer.

```bash
curl -s -X POST $API/internal/demo/fed/faults \
  -H "Authorization: Bearer $ADMIN" -H "Content-Type: application/json" \
  -d '{"fail_before": 0, "drop_response": 1.0, "reject": 0}'
```

**POST /internal/demo/chain/deposit.** Sends test USDC from a demo wallet to a client's deposit address (assigning one if needed). Needs the USDC rail and `TESSERA_DEMO_FUNDER_KEY`; without them it returns the same `404` as when the dashboard is off. It returns as soon as the transaction is sent. The deposit is credited later, once it is final.

| Parameter | Meaning |
|---|---|
| `client` | An `acct_` ID. |
| `cents` | 1 to 100,000. Each cent is 10,000 USDC base units. |

Response `200`:

```json
{
  "deposit_address": "0x5a0b54d5dc17e0aadc383d2db43b0a0d3e029c4c",
  "tx_hash": "0x3f9c2a7e5b1d8046c3e2f1a0b9d8c7e6f5a4b3c2d1e0f9a8b7c6d5e4f3a2b1c0",
  "units": "25000000"
}
```

Errors: `400 parameter_invalid` (`cents`, `client`), `400 invalid_request` (no deposit addresses left in the pool), `404 resource_missing` (also when the demo wallet key cannot be used), `502 chain_unavailable`, `502 chain_error`.

**GET /internal/demo/chain/tx/{hash}.** A transaction as the chain node reports it, with token transfers decoded. Used when the chain has no public block explorer (such as a local test chain). Needs the USDC rail.

Response `200`:

```json
{
  "block": 18234,
  "confirmations": 4,
  "from": "0x9b1e7c6d5a4f3e2d1c0b9a8f7e6d5c4b3a2f1e0d",
  "gas_used": 51234,
  "hash": "0x3f9c2a7e5b1d8046c3e2f1a0b9d8c7e6f5a4b3c2d1e0f9a8b7c6d5e4f3a2b1c0",
  "nonce": 17,
  "status": "success",
  "to": "0x036cbd53842c5426634e7929541ec2318f3dcf7e",
  "transfers": [
    {
      "from": "0x9b1e7c6d5a4f3e2d1c0b9a8f7e6d5c4b3a2f1e0d",
      "to": "0x5a0b54d5dc17e0aadc383d2db43b0a0d3e029c4c",
      "token": "0x036cbd53842c5426634e7929541ec2318f3dcf7e",
      "units": "25000000"
    }
  ]
}
```

`status` is `success`, `reverted` or `pending`. `confirmations` counts the transaction's own block. Errors: `400 parameter_invalid` (not a 32-byte hex hash), `404 resource_missing` (unknown transaction), `502 chain_unavailable` (the node did not answer or refused, for example because of a rate limit; these calls are not retried).

**GET /internal/demo/chain/activity.** The bank's 25 most recent on-chain transactions, newest first: USDC payouts that have a transaction hash, and USDC deposits. Also reports who owns the payout vault and, if the owner is a Safe multisignature wallet, how many owners it has and how many signatures it needs. Needs the USDC rail.

Response `200`:

```json
{
  "items": [
    {
      "amount": 5000,
      "client": "Northwind Traders",
      "created": 1796652400,
      "id": "pay_01jfzb2d4f6h8k0m2p4r6t8v0x",
      "kind": "payout",
      "status": "completed",
      "tx_hash": "0x7d1e9c3b5a2f8e4d6c0b1a9f8e7d6c5b4a3f2e1d0c9b8a7f6e5d4c3b2a1f0e9d"
    },
    {
      "amount": 2500,
      "client": "Northwind Traders",
      "created": 1796652000,
      "id": "inb_01jfza8e2g4j6m8p0r2t4w6y8z",
      "kind": "deposit",
      "status": "credited",
      "tx_hash": "0x3f9c2a7e5b1d8046c3e2f1a0b9d8c7e6f5a4b3c2d1e0f9a8b7c6d5e4f3a2b1c0"
    }
  ],
  "vault_owner": {
    "address": "0x4c2d8e6f0a1b3c5d7e9f2a4b6c8d0e1f3a5b7c9d",
    "safe_owners": 3,
    "safe_threshold": 2
  }
}
```

`client` is the client's name, or `null` for a deposit that matched no client. `vault_owner` is `null` if the owner could not be read. `safe_threshold` is `null` when the owner is not a Safe or the call to read it failed. `safe_owners` is `null` for a contract that is not a Safe and `0` for an ordinary key account, so use `safe_threshold` to tell whether the owner is a Safe. Errors: `500 internal_error` on a database failure.

---

## 8. Environment variables

Settings that control access and request handling. All are read at start-up.

| Variable | Default | Meaning |
|---|---|---|
| `TESSERA_ADMIN_TOKEN` | none | Required. At least 16 characters. The service refuses to start without it. |
| `TESSERA_FED_TOKEN` | unset | Token for `/internal/fedwire/*`. If set, at least 16 characters and different from the admin token. If unset, the admin token is accepted there (a warning is logged). |
| `TESSERA_METRICS_TOKEN` | unset | Read-only token for `/internal/metrics`. Same rules as the Fed token. The admin token always works there too. |
| `TESSERA_REVIEWER_TOKENS` | unset | `name=token,name=token`. Checked at startup: every entry must be `name=token` with a non-empty name and a token of at least 16 characters, names and tokens must be unique, and no token may equal the admin, Fed or metrics token. Any bad entry stops the service from starting. If the variable is unset or empty, the service refuses to start unless `TESSERA_DEMO_REVIEWERS=on` or `TESSERA_DASHBOARD=on`; then reviewer endpoints use the admin token and take the name from the body (demo mode, with a warning logged). |
| `TESSERA_DEMO_REVIEWERS` | `off` | `on` allows running without reviewer tokens (local demos only). |
| `TESSERA_DUAL_CONTROL_CENTS` | `5000000` | Amount at or above which approvals, releases and assignments need two reviewers. |
| `TESSERA_ROUTING` | `021000021` | This bank's ABA routing number, shown to clients and required on incoming wires. |
| `TESSERA_ADDR` | `127.0.0.1:8080` | Address the service listens on. |
| `TESSERA_RATE_LIMIT` | `1000` | Requests per window per source address. |
| `TESSERA_RATE_WINDOW_SECS` | `60` | Rate limit window in seconds. |
| `TESSERA_ALLOW_PRIVATE_WEBHOOKS` | `off` | `on` allows `http` and private addresses for webhooks. Demos and tests only. |
| `TESSERA_DASHBOARD` | `off` | `on` serves `/dashboard` and the demo endpoints. Demos only. |
| `TESSERA_EXPLORER_URL` | from the chain ID | Block explorer base URL for the dashboard's links, returned as `explorer_url` by `/internal/status`. If unset, chosen from the chain ID: `https://sepolia.basescan.org` for 84532, `https://basescan.org` for 8453, none otherwise. |
| `TESSERA_DEMO_FUNDER_KEY` | unset | Demo only. Private key of a test wallet used by `/internal/demo/chain/deposit`. Read only when the dashboard is on and USDC is enabled. |
| `TESSERA_DEMO_DEPOSIT_CENTS` | `2500` | Demo only. How much the dashboard's test deposit button sends, in cents. Values outside 1 to 100,000 fall back to the default. |

The USDC rail and its chain settings (`BASE_RPC_URL`, `PAYOUT_VAULT_ADDRESS`, `OPERATOR_PRIVATE_KEY` and the `BASE_*` tuning variables) are described in the [testnet runbook](testnet.md#configuration).
