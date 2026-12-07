# 0010: The vault is owned by a 2-of-3 Safe

**Status:** accepted

## Context
The vault has three roles. The operator pays out (the service holds this
key). The guardian can pause. The owner can change the operator, the guardian
and the daily limit, and unpause. Whoever holds the owner key can therefore
undo every other control. A single owner key is a single point of failure,
both for theft and for loss.

## Decision
- The owner is a Safe multisig wallet with three owners and a threshold of
  two, using the canonical Safe v1.4.1 contracts. Any owner action needs two
  signatures.
- Ownership moves in two steps (`transferOwnership`, then `acceptOwnership`
  from the new owner), so a typo cannot hand the vault to an address nobody
  controls. `scripts/testnet-setup.sh` deploys the vault, creates the Safe
  and has the Safe accept ownership with two signatures.
- The operator key stays a single key, because payouts must be automatic.
  Its damage is capped by the daily limit and the exactly-once rule, and the
  guardian can pause it.
- An MPC wallet would also meet the goal. A Safe was chosen because it is
  open source, widely audited and verifiable on chain without a vendor.

## Consequences
- Stealing one owner key is not enough to take over the vault.
- Owner actions are slower (two people must sign), which is acceptable for
  rare configuration changes.
- On a real network the three owner keys would be hardware wallets held by
  different people. On testnet they are ordinary keys in a local `.env`.
