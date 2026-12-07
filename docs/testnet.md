# Running Tessera on Base Sepolia

This runbook covers running Tessera against Base Sepolia, the public test network of Base (a network built on top of Ethereum). It explains how to deploy your own `PayoutVault` with a Safe multisig as its owner, fund it with test USDC, run the demo in the terminal or with the dashboard, and look after the deployment afterwards.

Test ETH and test USDC have no value. Still, treat the keys in this runbook with care, and never use them on a main network.

## Contents

1. [The live deployment](#the-live-deployment)
2. [What you need](#what-you-need)
3. [Generate the keys](#generate-the-keys)
4. [Deploy the vault and the Safe](#deploy-the-vault-and-the-safe)
5. [Fund the vault](#fund-the-vault)
6. [Run the demo](#run-the-demo)
7. [Configuration](#configuration)
8. [What each key can do](#what-each-key-can-do)
9. [Owner actions through the Safe](#owner-actions-through-the-safe)
10. [Recover test USDC from deposit addresses](#recover-test-usdc-from-deposit-addresses)
11. [Troubleshooting](#troubleshooting)

## The live deployment

A vault is already deployed on Base Sepolia (chain ID 84532):

| Contract | Address |
|---|---|
| PayoutVault | [`0x5966944f3E1ae0D0f340f43B373FF626FA411085`](https://sepolia.basescan.org/address/0x5966944f3E1ae0D0f340f43B373FF626FA411085) |
| Owner: a 2-of-3 Safe | [`0xD04cAb42A29D8ed0c50f2b0f5CB91128Cc33a004`](https://sepolia.basescan.org/address/0xD04cAb42A29D8ed0c50f2b0f5CB91128Cc33a004) |
| USDC (Circle, testnet) | [`0x036CbD53842c5426634e7929541eC2318f3dCF7e`](https://sepolia.basescan.org/address/0x036CbD53842c5426634e7929541eC2318f3dCF7e) |

Basescan is the block explorer for Base. Its pages show every transaction, the vault's verified source code, and the Safe's owners and threshold.

Running the demo against this vault needs its operator key, so to try everything yourself, deploy your own vault as described below.

## What you need

**Tools.** The scripts use Foundry (`forge` and `cast`), Docker (for Postgres), a Rust toolchain (`cargo`), `jq` and `curl`.

**An RPC URL.** This is the HTTPS address of a Base Sepolia node, which the scripts and the service use to read the chain and send transactions. The public endpoint `https://sepolia.base.org` works for light use. A free account with an RPC provider is usually more reliable. Keep a URL that contains a provider key in `.env` only.

Free RPC tiers have two limits that matter here:

- They limit how many blocks one `eth_getLogs` call may cover. `eth_getLogs` is the call that finds token transfers and vault events; some free tiers allow only 10 blocks per call. The service splits its searches into ranges of `BASE_LOG_CHUNK_BLOCKS` blocks, and `testnet-demo.sh` sets this to 10 unless you set it yourself.
- They limit how many requests you may send per second, and answer with HTTP 429 ("too many requests") above that. The service retries rate-limited calls with backoff (waiting longer after each try), so short bursts only slow it down. See [Troubleshooting](#troubleshooting) for what happens when the limit is hit for longer.

**Test ETH.** Every transaction pays a small fee in ETH, called gas. Get Base Sepolia ETH from a faucet (a site that hands out test coins); Base's documentation lists several. These accounts need some:

- the deployer, which pays for the whole setup;
- the operator, which pays for every payout;
- the funder wallet used by the demo, which sends test deposits;
- the guardian, only if you want it to be able to pause the vault.

**Test USDC.** Get it from Circle's faucet at `faucet.circle.com`; pick Base Sepolia. Circle's test USDC on Base Sepolia is the token at `0x036CbD53842c5426634e7929541eC2318f3dCF7e`. Send some to the vault (for payouts) and some to the funder wallet (for test deposits).

## Generate the keys

Create a new key for each role with `cast wallet new`. It prints an address and a private key.

```bash
cast wallet new
```

You need seven:

| Role | Used by | Needs ETH |
|---|---|---|
| Deployer | `testnet-setup.sh`. Deploys the vault, creates the Safe and submits the Safe transaction that takes ownership. | Yes |
| Operator | The Tessera service. Signs payouts. | Yes |
| Guardian | Whoever may pause the vault in an emergency. | Only to pause |
| Safe owner 1, 2 and 3 | Sign owner actions. Two of the three must sign each one. | No, if someone else submits the transaction |
| Funder | `testnet-demo.sh`. Sends test deposits and receives test payouts. | Yes, and some test USDC |

The deployer, operator and guardian must be three different addresses; the deploy script refuses anything else. On a real network the three Safe owners would be different people, each with a hardware wallet.

Put the keys in `.env` in the repository root. Git ignores `.env`, and both scripts read it. The names the scripts expect:

```bash
BASE_SEPOLIA_RPC_URL=https://sepolia.base.org
DEPLOYER_PRIVATE_KEY=<deployer private key>
OPERATOR_ADDRESS=<operator address>
OPERATOR_PRIVATE_KEY=<operator private key>
GUARDIAN_ADDRESS=<guardian address>
SAFE_OWNER1_KEY=<owner 1 private key>
SAFE_OWNER2_KEY=<owner 2 private key>
SAFE_OWNER3_KEY=<owner 3 private key>
FUNDER_PRIVATE_KEY=<funder private key>
# Optional: verify the vault's source code on Basescan
ETHERSCAN_API_KEY=<API key>
```

`.env.example` lists the service's own settings. `BASE_RPC_URL` there is the URL the service uses; `BASE_SEPOLIA_RPC_URL` is the one the scripts and Foundry use. `testnet-demo.sh` passes `BASE_SEPOLIA_RPC_URL` to the service as `BASE_RPC_URL`.

## Deploy the vault and the Safe

```bash
./scripts/testnet-setup.sh
```

The script:

1. Checks that the RPC URL is Base Sepolia (chain ID 84532) and that the Safe contracts it needs exist there.
2. Deploys a `PayoutVault` for Circle's test USDC, with the deployer as the first owner and your operator and guardian. The daily limit is `DAILY_LIMIT` base units, 1,000,000,000 (1,000 USDC) unless you set it. The deploy script also checks that the token has 6 decimals and that the three roles are different addresses.
3. Creates a 2-of-3 Safe from the three owner keys. A Safe is a smart contract wallet that only acts when enough of its owners have signed. The script uses the canonical Safe v1.4.1 contracts, which are deployed at the same addresses on many chains: the proxy factory `0x4e1DCf7AD4e460CfD30791CCC4F9c8a4f820ec67`, the SafeL2 singleton `0x29fcB43b46531BcA003ddC8FCB67FFE91900C762` and the fallback handler `0xfd0732Dc9E303f09fCEf3a7388Ad10A83459Ec99`. It checks that the new Safe's threshold is 2.
4. Hands vault ownership to the Safe in two steps. The deployer proposes the Safe as the new owner (`transferOwnership`), then the Safe accepts (`acceptOwnership`) in a Safe transaction signed by owners 1 and 2. Nothing changes until the new owner accepts, so a mistyped address cannot take control. The script then reads `owner()` from the vault to confirm the Safe is the owner.
5. If `ETHERSCAN_API_KEY` is set, verifies the vault's source code on Basescan. If verification does not finish, the script says so and carries on; you can run `forge verify-contract` again later.

At the end it prints the vault and Safe addresses with their Basescan links. Add the vault address to `.env`:

```bash
PAYOUT_VAULT_ADDRESS=<vault address printed by the script>
```

Keep the Safe address too. You need it for owner actions.

## Fund the vault

The vault pays out only USDC that it holds. Send it some test USDC, either straight from Circle's faucet (enter the vault's address) or from the funder wallet:

```bash
USDC=0x036CbD53842c5426634e7929541eC2318f3dCF7e
# 10 USDC; USDC has 6 decimals, so 1 USDC is 1,000,000 base units
cast send "$USDC" 'transfer(address,uint256)(bool)' "$PAYOUT_VAULT_ADDRESS" 10000000 \
  --private-key "$FUNDER_PRIVATE_KEY" --rpc-url "$BASE_SEPOLIA_RPC_URL"
cast call "$USDC" 'balanceOf(address)(uint256)' "$PAYOUT_VAULT_ADDRESS" --rpc-url "$BASE_SEPOLIA_RPC_URL"
```

The vault has no withdraw function. USDC leaves it only through `payout`, which only the operator can call. To get test USDC back out, make a payment from Tessera to your own wallet.

The ledger must also know about the USDC in the vault. `testnet-demo.sh` does this itself at the start of every run: it reads the vault's balance and records it with `POST /internal/treasury/usdc`. If you run the service yourself, make that call with the vault's exact balance. The first call for a vault also saves the vault's lifetime payout counter as a baseline, so payouts from earlier runs are not reported as breaks (see the [API reference](api.md#post-internaltreasuryusdc)).

## Run the demo

`testnet-demo.sh` needs `BASE_SEPOLIA_RPC_URL`, `PAYOUT_VAULT_ADDRESS`, `OPERATOR_PRIVATE_KEY` and `FUNDER_PRIVATE_KEY`, from the environment or `.env`.

Both modes start the same way. The script reads the vault's token and balance and the current block number, starts Postgres with Docker Compose, and creates a new database named `tessera_testnet_<date and time>`, so every run starts from an empty ledger. It builds and starts the Fedwire simulator and the Tessera service on `127.0.0.1:8080`, with:

- `BASE_CONFIRMATIONS=3` and `BASE_FINALITY=confirmations`, so a transaction counts as final once it is 3 blocks deep;
- `BASE_DEPOSIT_START_BLOCK` set to the block at the start of the run, so the deposit scanner does not read older blocks;
- `BASE_LOG_CHUNK_BLOCKS=10`, unless you set it;
- the dashboard on, with the funder as the demo wallet and a test deposit button that sends 25 cents;
- Fedwire hours always open, so the simulated wires do not wait for a business day.

Then it records the vault's balance in the ledger as described above. When the script exits (at the end of the walkthrough, or when you press Ctrl-C), it stops the service and the simulator and prints the folder that holds their logs. Postgres keeps running in Docker; stop it with `docker compose down`.

### Walkthrough mode

```bash
./scripts/testnet-demo.sh
```

The script runs these steps in the terminal and prints each result:

1. Creates a client.
2. Generates a new deposit address with `cast wallet new`, saves its key in `.testnet/deposit-wallets.txt`, adds it to the address pool and gives it to the client.
3. Has the Fedwire simulator wire $5.00 in to the client.
4. Pays $0.50 out to the funder wallet as USDC, and waits until the payment is `completed` (3 confirmations). It prints the transaction's Basescan link.
5. Sends 0.25 USDC from the funder wallet to the client's deposit address, and waits until the deposit is credited. The client's balance is then 475 cents.
6. Runs the ledger invariant checks and reconciles the ledger with the chain.

The wait for the payout gives up after about 150 seconds and stops the script. The wait for the deposit also lasts up to about 150 seconds; after that the script carries on and prints the balance as it is. The vault needs at least 0.50 USDC, and the funder at least 0.25 USDC plus some ETH.

### Dashboard mode

```bash
./scripts/testnet-demo.sh dashboard
```

Instead of the walkthrough, the script creates three new deposit addresses (keys saved in `.testnet/deposit-wallets.txt`), adds them to the pool, and prints the dashboard URL. If the `open` command exists (as on macOS), it opens the page. The URL carries the admin token after `#`, a part of the URL that browsers never send to a server. The service keeps running until you press Ctrl-C.

The dashboard creates a demo client for itself. In the USDC panel you can send a payout to any wallet (it suggests the funder wallet, so test USDC goes back where it came from) and send the client a test deposit from the funder wallet. The scenario buttons, the ledger, the review queue and reconciliation work as in the local demo. Transaction hashes link to `https://sepolia.basescan.org`, chosen from the chain ID. The page also shows the vault's owner and, for a Safe, its threshold (for example "2-of-3 Safe").

## Configuration

To run the service yourself against Base Sepolia, set these variables. The first three together turn the USDC rail on; without all three it stays off.

| Variable | Default | Meaning |
|---|---|---|
| `BASE_RPC_URL` | none | The RPC URL the service uses. |
| `PAYOUT_VAULT_ADDRESS` | none | The vault. At startup the service checks that a contract is there and that its token has 6 decimals. |
| `OPERATOR_PRIVATE_KEY` | none | The operator key. Testnets and development only. |
| `BASE_CONFIRMATIONS` | `3` | How many blocks deep a payout or deposit must be before it counts as final. The transaction's own block counts as the first. |
| `BASE_FINALITY` | `safe` | `safe` also waits for the chain's "safe" block, the newest block that the node treats as unlikely to be reorganised (on Base, its data has been posted to Ethereum). `confirmations` only counts blocks: faster, for demos and testnets. Any value other than `confirmations` means `safe`. |
| `BASE_LOG_CHUNK_BLOCKS` | `500` | The most blocks one `eth_getLogs` call covers. Use `10` with free RPC tiers. |
| `BASE_LOG_LOOKBACK_BLOCKS` | `9000` | How far back the service searches the vault's events for a payout when its own transaction records do not show it. This search is a fallback and rarely runs. With 10-block chunks a full search is up to 900 calls. |
| `BASE_DEPOSIT_START_BLOCK` | unset | The first block the deposit scanner reads when the database has no scan position yet. If unset, it starts at the newest final block. It has no effect once scanning has started. |
| `BASE_POLL_MS` | `2000` | Milliseconds between deposit scans. Raise it to send fewer requests. Other workers poll every 250 ms but only call the chain when a payment needs it. |
| `TESSERA_EXPLORER_URL` | from the chain ID | Block explorer for the dashboard's links. If unset, the service asks the node for its chain ID at startup: 84532 gives `https://sepolia.basescan.org`, 8453 gives `https://basescan.org`, anything else gives none. |
| `TESSERA_DASHBOARD` | `off` | `on` serves `/dashboard` and the demo endpoints. Demos only. |
| `TESSERA_DEMO_FUNDER_KEY` | unset | Demo only. Private key of the wallet the dashboard's test deposit button sends from. Used only when the dashboard and the USDC rail are both on. |
| `TESSERA_DEMO_DEPOSIT_CENTS` | `2500` | Demo only. How much the test deposit button sends, in cents (1 to 100,000; other values fall back to the default). |

Deposit addresses come from a pool. Add addresses you control with `POST /internal/deposit_addresses` before clients ask for one. See the [API reference](api.md) for this and the other operations endpoints.

## What each key can do

The vault has three roles. Here is what each can and cannot do.

**Operator** (the key the service holds). It can call `payout` and nothing else. A payout only succeeds when:

- the vault is not paused;
- the message ID has never been paid before (each payment has one, so a payment can never be paid twice);
- the amount fits in what is left of today's daily limit (days are UTC calendar days);
- the recipient is not the zero address, the vault or the token contract.

The operator cannot change the roles or the limit, cannot pause or unpause, and cannot take ownership. If the operator key is stolen, the most it can move is the daily limit per day. Because the limit resets at midnight UTC, up to twice the limit can leave across one midnight.

**Guardian.** It can pause the vault, which stops all payouts at once. It cannot unpause.

```bash
cast send "$PAYOUT_VAULT_ADDRESS" 'pause()' --private-key <guardian key> --rpc-url "$BASE_SEPOLIA_RPC_URL"
```

**Owner** (the 2-of-3 Safe). It can set the operator (`setOperator`), the guardian (`setGuardian`) and the daily limit (`setDailyLimit`), unpause, pause, and propose a new owner (`transferOwnership`, which the new owner must then accept). Every one of these needs two owner signatures.

Nobody, the owner included, can take USDC out of the vault except through `payout`.

While the vault is paused, or today's limit is used up, new USDC payments wait in `unknown` and the service tries them again with backoff. A payment larger than the whole daily limit is rejected and the money goes back to the client's balance.

## Owner actions through the Safe

An owner action is a Safe transaction: a call from the Safe to the vault that runs only when two owners have signed it.

### With the Safe web app

1. Open the Safe web app at `app.safe.global`, choose Base Sepolia, and add your Safe by its address.
2. Connect a browser wallet holding one of the owner keys (import the test key into the wallet).
3. Create a new transaction with the Transaction Builder. Enter the vault address, pick the function (for example `unpause` or `setDailyLimit`), fill in its values and sign. This proposes the transaction.
4. Connect a second owner's wallet, open the pending transaction, and sign it.
5. Execute it. Whoever executes pays the gas, so that wallet needs some ETH.

### With cast

This follows the same steps as `testnet-setup.sh`. The example sets the daily limit to 2,000 USDC. It signs with owners 1 and 2 and submits from the deployer, which has ETH.

```bash
RPC=$BASE_SEPOLIA_RPC_URL
VAULT=$PAYOUT_VAULT_ADDRESS
SAFE=<your Safe address>
ZERO=0x0000000000000000000000000000000000000000

# The call the Safe should make.
data=$(cast calldata 'setDailyLimit(uint256)' 2000000000)

# The hash the owners sign. It includes the Safe's current nonce
# (a counter of executed Safe transactions), so each signature works once.
nonce=$(cast call "$SAFE" 'nonce()(uint256)' --rpc-url "$RPC")
hash=$(cast call "$SAFE" \
  'getTransactionHash(address,uint256,bytes,uint8,uint256,uint256,uint256,address,address,uint256)(bytes32)' \
  "$VAULT" 0 "$data" 0 0 0 0 $ZERO $ZERO "$nonce" --rpc-url "$RPC")

# Two owners sign the hash as it is (--no-hash). The Safe wants the
# signatures ordered by signer address.
sigs=$(for k in "$SAFE_OWNER1_KEY" "$SAFE_OWNER2_KEY"; do
  echo "$(cast wallet address --private-key "$k" | tr 'A-F' 'a-f') $(cast wallet sign --no-hash "$hash" --private-key "$k")"
done | sort | awk '{printf "%s", substr($2, 3)}')

# Anyone may submit the signed transaction; the submitter pays the gas.
cast send "$SAFE" \
  'execTransaction(address,uint256,bytes,uint8,uint256,uint256,uint256,address,address,bytes)' \
  "$VAULT" 0 "$data" 0 0 0 0 $ZERO $ZERO "0x$sigs" \
  --rpc-url "$RPC" --private-key "$DEPLOYER_PRIVATE_KEY"

cast call "$VAULT" 'dailyLimit()(uint256)' --rpc-url "$RPC"
```

For another action, change `data`, for example `cast calldata 'unpause()'` or `cast calldata 'setGuardian(address)' <new guardian>`.

## Recover test USDC from deposit addresses

USDC sent to a deposit address stays there. The demo creates each deposit address with `cast wallet new` and appends a line to `.testnet/deposit-wallets.txt`:

```
<run id> <address> <private key>
```

The `.testnet/` folder is ignored by git. Keep it private and do not copy it anywhere public.

To move the USDC back to the funder wallet:

```bash
RPC=$BASE_SEPOLIA_RPC_URL
USDC=0x036CbD53842c5426634e7929541eC2318f3dCF7e
ADDR=<deposit address from the file>
FUNDER=$(cast wallet address --private-key "$FUNDER_PRIVATE_KEY")

# How much it holds, in base units.
cast call "$USDC" 'balanceOf(address)(uint256)' "$ADDR" --rpc-url "$RPC"

# The deposit address needs a little ETH to pay for the transfer.
cast send "$ADDR" --value 0.0001ether --private-key "$FUNDER_PRIVATE_KEY" --rpc-url "$RPC"

# Send the USDC back, signed with the deposit address's key from the file.
cast send "$USDC" 'transfer(address,uint256)(bool)' "$FUNDER" <units> \
  --private-key <key from the file> --rpc-url "$RPC"
```

Do this only for runs that have finished. Reconciliation compares the USDC at the deposit addresses a service watches with what its ledger credited, so moving USDC out of an address that a running service still watches shows up as a break. Each run uses a new database, so a new run does not watch the addresses of earlier runs.

## Troubleshooting

**HTTP 429 or "rate limited" in the logs.** The RPC provider is refusing requests. The service retries these calls up to 8 times with growing waits. If they still fail, the work is tried again on a later pass: payouts wait in `unknown`, and deposits are credited later. Lasting 429s mean the provider's limit is too low for the load. Use a provider account with a higher limit, or raise `BASE_POLL_MS` to scan for deposits less often. The dashboard's transaction view and chain activity panel ask the node once, without retries, so they may show an error while the limit lasts.

**`eth_getLogs` errors about the block range.** The provider allows fewer blocks per call than `BASE_LOG_CHUNK_BLOCKS`. Set it to `10`.

**Reconciliation says "Partly checked".** The dashboard shows this when the reconciliation report has no breaks but some checks could not run. Call `GET /internal/reconciliation` and read `unavailable`: each entry names a check, usually a chain read that was rate limited. Run reconciliation again later. If the same report also has a break about deposit addresses, and `unavailable` lists one of those addresses, run it again before you investigate: an address that could not be read is left out of the on-chain total, which can make the totals differ.

**A payment sits in `unknown`.** The service sent the payout, or tried to, and did not get a clear answer: the RPC did not respond, or the vault refused for a reason that may clear up (paused, today's limit used up, not enough USDC, or the key is not the vault's operator). The service never sends blindly in this state. After `TESSERA_RECOVERY_GRACE_SECS` (30 seconds by default, 20 in the demo) it asks the vault whether that payment's message ID has been paid, and sends again only if it has not. It keeps asking with backoff (waits that double each time, up to 5 minutes plus some random extra) until it gets an answer. Check the service log for the reason, and for a paused vault, unpause it through the Safe.

**Payments sit in `submitted`, or deposits take a long time to be credited.** They are waiting for finality. With `BASE_FINALITY=safe` (the default when you run the service yourself) the service also waits for the chain's safe block, which on Base usually takes several minutes. The demo uses `BASE_FINALITY=confirmations` with 3 blocks, which takes a few seconds. Set the variables in [Configuration](#configuration) to choose. A higher `BASE_CONFIRMATIONS` also means a longer wait.

**The service does not start.** At startup it checks the vault: the RPC must answer, a contract must be at `PAYOUT_VAULT_ADDRESS`, and the vault's token must have 6 decimals. The error message says which check failed.

**The dashboard shows a local transaction view instead of Basescan links.** The service could not read the chain ID at startup, so it did not pick an explorer. Set `TESSERA_EXPLORER_URL=https://sepolia.basescan.org` and restart.

**The walkthrough stops with "did not reach completed".** The payout took longer than the script waits (about 150 seconds), usually because of rate limits or a slow RPC. The service log (its folder is printed when the script exits) shows what the payment was waiting for.
