//! Deterministic simulation of the payment core against a faulty rail.
//!
//! The engine here is an in-memory stand-in for the Postgres-backed service:
//! same journals, same state machine, same idempotency and recovery rules.
//! The harness drives random payments, injects faults (dropped responses,
//! connection errors, crashes between send and record, client retries), runs
//! recovery, and then checks invariants. A given seed always reproduces the
//! same run.

use ledger_core::posting::{self, Legs};
use ledger_core::{
    accounts, AccountId, Bucket, Currency, Journal, JournalBuilder, JournalId, LedgerError, Money,
    PaymentId, PaymentStatus, Rail, TransitionError,
};
use rails::fedwire_sim::{FaultConfig, FedwireSim};
use rails::{message_id_for, Beneficiary, Instruction, RailAdapter, RailStatus, SubmitOutcome};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct SimConfig {
    pub seed: u64,
    pub clients: usize,
    pub payments: usize,
    /// Starting balance per client, in cents.
    pub initial_balance_minor: i64,
    pub faults: FaultConfig,
    /// Probability the worker crashes after sending, before recording the result.
    pub crash_after_send: f64,
    /// Probability the client retries the API call with the same idempotency key.
    pub client_retry: f64,
    /// Probability of an inbound deposit to a random client before each payment.
    pub inbound_rate: f64,
    /// Deliberately broken mode: on an unknown outcome, resend with a *new*
    /// message ID instead of querying the rail. The harness should catch this.
    pub naive_retry: bool,
}

impl Default for SimConfig {
    fn default() -> Self {
        Self {
            seed: 42,
            clients: 20,
            payments: 10_000,
            initial_balance_minor: 1_000_000,
            faults: FaultConfig {
                fail_before: 0.02,
                drop_response: 0.05,
                reject: 0.03,
            },
            crash_after_send: 0.03,
            client_retry: 0.10,
            inbound_rate: 0.5,
            naive_retry: false,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct Report {
    pub attempted: usize,
    pub deposits: usize,
    pub accepted: usize,
    pub insufficient_funds: usize,
    pub idempotent_replays: usize,
    pub completed: usize,
    pub rejected_by_rail: usize,
    pub unknown_outcomes: usize,
    pub crashes: usize,
    pub recovered: usize,
    pub journals: usize,
    pub violations: Vec<String>,
}

impl Report {
    pub fn faults_injected(&self) -> usize {
        self.unknown_outcomes + self.crashes + self.idempotent_replays
    }
}

#[derive(Debug)]
pub enum EngineError {
    InsufficientFunds,
    Ledger(LedgerError),
    Transition(TransitionError),
    UnknownPayment,
}

impl From<LedgerError> for EngineError {
    fn from(e: LedgerError) -> Self {
        Self::Ledger(e)
    }
}
impl From<TransitionError> for EngineError {
    fn from(e: TransitionError) -> Self {
        Self::Transition(e)
    }
}

#[derive(Debug, Clone)]
struct PaymentRec {
    client: AccountId,
    amount: Money,
    status: PaymentStatus,
    message_id: String,
}

/// In-memory payment core. Each public method corresponds to one database
/// transaction in the real service.
pub struct Engine {
    balances: BTreeMap<(AccountId, Bucket), i64>,
    journals: Vec<Journal>,
    payments: BTreeMap<PaymentId, PaymentRec>,
    idempotency: BTreeMap<(AccountId, String), PaymentId>,
    next_journal: u64,
    next_payment: u64,
    fed_master: AccountId,
    in_flight: AccountId,
    funded_total: i64,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    pub fn new() -> Self {
        Self {
            balances: BTreeMap::new(),
            journals: Vec::new(),
            payments: BTreeMap::new(),
            idempotency: BTreeMap::new(),
            next_journal: 0,
            next_payment: 0,
            fed_master: accounts::fed_master(),
            in_flight: accounts::in_flight_fedwire(),
            funded_total: 0,
        }
    }

    fn journal(&mut self, desc: &str) -> JournalBuilder {
        let id = self.next_journal_id();
        JournalBuilder::new(id, desc)
    }

    fn post(&mut self, j: Journal) {
        for e in j.entries() {
            *self
                .balances
                .entry((e.account.clone(), e.bucket))
                .or_insert(0) += e.amount.minor();
        }
        self.journals.push(j);
    }

    fn raw(&self, account: &AccountId, bucket: Bucket) -> i64 {
        self.balances
            .get(&(account.clone(), bucket))
            .copied()
            .unwrap_or(0)
    }

    /// Client balances are liabilities (credit-normal), so flip the sign.
    pub fn client_balance(&self, client: &AccountId, bucket: Bucket) -> i64 {
        -self.raw(client, bucket)
    }

    /// Inbound deposit: reserves up (debit asset), client balance up (credit liability).
    pub fn fund(&mut self, client: &AccountId, minor: i64) -> Result<(), EngineError> {
        let amt = Money::new(minor, Currency::Usd);
        let fed = self.fed_master.clone();
        let j = self
            .journal("inbound deposit")
            .transfer((&fed, Bucket::Available), (client, Bucket::Available), amt)?
            .build()?;
        self.post(j);
        self.funded_total += minor;
        Ok(())
    }

    /// `POST /payments`. Idempotent per (client, key). Places a hold.
    /// Returns the payment ID and whether this was a replay.
    pub fn create_payment(
        &mut self,
        client: &AccountId,
        idempotency_key: &str,
        minor: i64,
    ) -> Result<(PaymentId, bool), EngineError> {
        let k = (client.clone(), idempotency_key.to_owned());
        if let Some(id) = self.idempotency.get(&k) {
            return Ok((id.clone(), true));
        }
        if self.client_balance(client, Bucket::Available) < minor {
            return Err(EngineError::InsufficientFunds);
        }
        self.next_payment += 1;
        let id = PaymentId::from_suffix(self.next_payment);
        let amt = Money::new(minor, Currency::Usd);
        let jid = self.next_journal_id();
        let j = posting::hold(
            Legs {
                payment: &id,
                client,
                rail: Rail::Fedwire,
                amount: amt,
            },
            jid,
        )?;
        self.post(j);
        self.payments.insert(
            id.clone(),
            PaymentRec {
                client: client.clone(),
                amount: amt,
                status: PaymentStatus::Created,
                message_id: message_id_for(&id),
            },
        );
        self.idempotency.insert(k, id.clone());
        Ok((id, false))
    }

    pub fn status(&self, id: &PaymentId) -> Option<PaymentStatus> {
        self.payments.get(id).map(|p| p.status)
    }

    /// Move a payment through the state machine and post whatever journals the
    /// transition requires (same rules as the Postgres store).
    pub fn set_status(&mut self, id: &PaymentId, to: PaymentStatus) -> Result<(), EngineError> {
        let p = self
            .payments
            .get(id)
            .cloned()
            .ok_or(EngineError::UnknownPayment)?;
        let from = p.status;
        from.transition(to)?;
        let mut next = self.next_journal;
        let journals = posting::journals_for_transition(
            from,
            to,
            Legs {
                payment: id,
                client: &p.client,
                rail: Rail::Fedwire,
                amount: p.amount,
            },
            &mut || {
                next += 1;
                JournalId::from_suffix(next)
            },
        )?;
        self.next_journal = next;
        for j in journals {
            self.post(j);
        }
        if let Some(rec) = self.payments.get_mut(id) {
            rec.status = to;
        }
        Ok(())
    }

    fn next_journal_id(&mut self) -> JournalId {
        self.next_journal += 1;
        JournalId::from_suffix(self.next_journal)
    }

    fn instruction(&self, id: &PaymentId) -> Option<Instruction> {
        self.payments.get(id).map(|p| Instruction {
            payment: id.clone(),
            message_id: p.message_id.clone(),
            amount: p.amount,
            beneficiary: Beneficiary::BankAccount {
                name: "Beneficiary".into(),
                routing_number: "021000021".into(),
                account_number: "0".into(),
            },
            originator_name: p.client.to_string(),
            value_date: None,
            remittance: None,
        })
    }

    /// Rail confirmed settlement. Fedwire is final on acceptance, so this goes
    /// through `submitted` (hold -> in-flight) and straight on to `completed`
    /// (in-flight -> reserves), as the service does.
    pub fn complete(&mut self, id: &PaymentId) -> Result<(), EngineError> {
        if self.status(id) == Some(PaymentStatus::Submitting) {
            self.set_status(id, PaymentStatus::Submitted)?;
        }
        self.set_status(id, PaymentStatus::Completed)
    }

    /// Rail rejected: the transition posts the compensating journal.
    pub fn reject(&mut self, id: &PaymentId) -> Result<(), EngineError> {
        self.set_status(id, PaymentStatus::Rejected)
    }

    fn in_doubt(&self) -> Vec<PaymentId> {
        self.payments
            .iter()
            .filter(|(_, p)| matches!(p.status, PaymentStatus::Submitting | PaymentStatus::Unknown))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Check ledger and rail invariants. Empty vec = healthy.
    pub fn check_invariants(&self, rail: &FedwireSim) -> Vec<String> {
        let mut v = Vec::new();

        let total: i64 = self.balances.values().sum();
        if total != 0 {
            v.push(format!("ledger does not balance: sum = {total}"));
        }

        let mut held_expected: BTreeMap<AccountId, i64> = BTreeMap::new();
        let mut completed_total = 0i64;
        let mut completed_count = 0usize;
        for (id, p) in &self.payments {
            if !p.status.is_terminal() {
                v.push(format!("{id} not terminal: {:?}", p.status));
            }
            if p.status.holds_funds() {
                *held_expected.entry(p.client.clone()).or_insert(0) += p.amount.minor();
            }
            if p.status == PaymentStatus::Completed {
                completed_total += p.amount.minor();
                completed_count += 1;
            }
        }

        let in_flight = self.raw(&self.in_flight, Bucket::Available);
        if in_flight != 0 {
            v.push(format!(
                "in-flight clearing did not drain: {in_flight} with every payment terminal"
            ));
        }

        let clients: Vec<AccountId> = self
            .balances
            .keys()
            .map(|(a, _)| a.clone())
            .filter(|a| *a != self.fed_master && *a != self.in_flight)
            .collect();
        for c in clients {
            let avail = self.client_balance(&c, Bucket::Available);
            let held = self.client_balance(&c, Bucket::Held);
            if avail < 0 || held < 0 {
                v.push(format!("{c} overdrawn: available={avail} held={held}"));
            }
            let exp = held_expected.get(&c).copied().unwrap_or(0);
            if held != exp {
                v.push(format!("{c} held {held} != open payments {exp}"));
            }
        }

        if rail.settled_count() != completed_count {
            v.push(format!(
                "rail settled {} payments, ledger completed {completed_count} (double or lost payment)",
                rail.settled_count()
            ));
        }
        if rail.settled_total_minor() != completed_total {
            v.push(format!(
                "rail settled {} cents, ledger completed {completed_total} cents",
                rail.settled_total_minor()
            ));
        }
        let fed_out = self.funded_total - self.raw(&self.fed_master, Bucket::Available);
        if fed_out != rail.settled_total_minor() {
            v.push(format!(
                "reconciliation break: ledger reserves outflow {fed_out} != rail settled {}",
                rail.settled_total_minor()
            ));
        }
        v
    }
}

fn apply_outcome(
    engine: &mut Engine,
    id: &PaymentId,
    outcome: SubmitOutcome,
    report: &mut Report,
) -> Result<(), EngineError> {
    match outcome {
        SubmitOutcome::Accepted { .. } => {
            engine.complete(id)?;
            report.completed += 1;
        }
        SubmitOutcome::Rejected { .. } => {
            engine.reject(id)?;
            report.rejected_by_rail += 1;
        }
        SubmitOutcome::Unknown => {
            report.unknown_outcomes += 1;
            if engine.status(id) == Some(PaymentStatus::Submitting) {
                engine.set_status(id, PaymentStatus::Unknown)?;
            }
        }
    }
    Ok(())
}

/// Send to the rail. Status is set to `Submitting` *before* the call, so a
/// crash at any point leaves a record that recovery will find.
fn submit(
    engine: &mut Engine,
    rail: &mut FedwireSim,
    id: &PaymentId,
    cfg: &SimConfig,
    rng: &mut StdRng,
    report: &mut Report,
) -> Result<(), EngineError> {
    engine.set_status(id, PaymentStatus::Submitting)?;
    let Some(ix) = engine.instruction(id) else {
        return Err(EngineError::UnknownPayment);
    };
    // A connection error is treated as unknown: we cannot prove it wasn't received.
    let outcome = rail.submit(&ix).unwrap_or(SubmitOutcome::Unknown);

    if rng.gen_bool(cfg.crash_after_send) {
        report.crashes += 1;
        return Ok(()); // result lost; payment stays in Submitting
    }

    if cfg.naive_retry && outcome == SubmitOutcome::Unknown {
        // BUG (deliberate): resend with a fresh message ID instead of asking
        // the rail. If the first send went through, this pays twice.
        for attempt in 1..=10 {
            let retry = Instruction {
                message_id: format!("{}_retry{attempt}", ix.message_id),
                ..ix.clone()
            };
            let o = rail.submit(&retry).unwrap_or(SubmitOutcome::Unknown);
            if o != SubmitOutcome::Unknown {
                return apply_outcome(engine, id, o, report);
            }
        }
    }
    apply_outcome(engine, id, outcome, report)
}

/// Resolve every in-doubt payment by asking the rail. Resends only when the
/// rail confirms it never saw the message, and always with the same message ID.
fn recover(
    engine: &mut Engine,
    rail: &mut FedwireSim,
    report: &mut Report,
) -> Result<(), EngineError> {
    for _pass in 0..100 {
        let pending = engine.in_doubt();
        if pending.is_empty() {
            return Ok(());
        }
        for id in pending {
            let Some(ix) = engine.instruction(&id) else {
                continue;
            };
            let Ok(status) = rail.query(&ix.message_id) else {
                continue;
            };
            match status {
                RailStatus::Settled { .. } => {
                    engine.complete(&id)?;
                    report.completed += 1;
                    report.recovered += 1;
                }
                RailStatus::Rejected { .. } => {
                    engine.reject(&id)?;
                    report.rejected_by_rail += 1;
                    report.recovered += 1;
                }
                RailStatus::Pending { .. } => {}
                RailStatus::NotFound => {
                    let o = rail.submit(&ix).unwrap_or(SubmitOutcome::Unknown);
                    if o != SubmitOutcome::Unknown {
                        report.recovered += 1;
                    }
                    apply_outcome(engine, &id, o, report)?;
                }
            }
        }
    }
    Ok(())
}

pub fn run(cfg: &SimConfig) -> Report {
    let mut report = Report::default();
    let mut engine = Engine::new();
    let mut rail = FedwireSim::new(cfg.seed, cfg.faults);
    let mut rng = StdRng::seed_from_u64(cfg.seed.wrapping_add(1));

    let clients: Vec<AccountId> = (0..cfg.clients)
        .map(|i| AccountId::from_suffix(format!("client{i}")))
        .collect();

    let fail = |report: &mut Report, e: EngineError| {
        report.violations.push(format!("engine error: {e:?}"));
    };

    for c in &clients {
        if let Err(e) = engine.fund(c, cfg.initial_balance_minor) {
            fail(&mut report, e);
        }
    }

    for i in 0..cfg.payments {
        if rng.gen_bool(cfg.inbound_rate) {
            let c = &clients[rng.gen_range(0..clients.len())];
            let amt = rng.gen_range(1..=cfg.initial_balance_minor / 4);
            match engine.fund(c, amt) {
                Ok(()) => report.deposits += 1,
                Err(e) => fail(&mut report, e),
            }
        }

        report.attempted += 1;
        let client = &clients[rng.gen_range(0..clients.len())];
        let amount = rng.gen_range(1..=cfg.initial_balance_minor / 4);
        let key = format!("idem_{i}");

        let id = match engine.create_payment(client, &key, amount) {
            Ok((id, _)) => id,
            Err(EngineError::InsufficientFunds) => {
                report.insufficient_funds += 1;
                continue;
            }
            Err(e) => {
                fail(&mut report, e);
                continue;
            }
        };
        report.accepted += 1;

        // Client didn't see our response and retries with the same key.
        if rng.gen_bool(cfg.client_retry) {
            match engine.create_payment(client, &key, amount) {
                Ok((replayed, true)) if replayed == id => report.idempotent_replays += 1,
                other => report
                    .violations
                    .push(format!("idempotent replay returned {other:?} for {id}")),
            }
        }

        let step = engine
            .set_status(&id, PaymentStatus::Screening)
            .and_then(|_| engine.set_status(&id, PaymentStatus::Approved))
            .and_then(|_| submit(&mut engine, &mut rail, &id, cfg, &mut rng, &mut report));
        if let Err(e) = step {
            fail(&mut report, e);
        }

        // Periodic recovery sweep, like a background job.
        if i % 100 == 99 {
            if let Err(e) = recover(&mut engine, &mut rail, &mut report) {
                fail(&mut report, e);
            }
        }
    }

    if let Err(e) = recover(&mut engine, &mut rail, &mut report) {
        fail(&mut report, e);
    }

    report.journals = engine.journals.len();
    report.violations.extend(engine.check_invariants(&rail));
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn correct_engine_has_no_violations_across_seeds() {
        for seed in 0..20 {
            let r = run(&SimConfig {
                seed,
                payments: 2_000,
                ..SimConfig::default()
            });
            assert!(r.violations.is_empty(), "seed {seed}: {:?}", r.violations);
            assert!(
                r.crashes > 0 && r.unknown_outcomes > 0,
                "faults not exercised"
            );
        }
    }

    #[test]
    fn naive_retry_is_caught() {
        let r = run(&SimConfig {
            naive_retry: true,
            payments: 2_000,
            ..SimConfig::default()
        });
        assert!(
            r.violations.iter().any(|v| v.contains("double or lost")),
            "harness failed to detect double payment: {:?}",
            r.violations
        );
    }

    #[test]
    fn no_faults_all_terminal() {
        let r = run(&SimConfig {
            faults: FaultConfig::NONE,
            crash_after_send: 0.0,
            client_retry: 0.0,
            payments: 500,
            ..SimConfig::default()
        });
        assert!(r.violations.is_empty(), "{:?}", r.violations);
        assert_eq!(r.recovered, 0);
    }
}
