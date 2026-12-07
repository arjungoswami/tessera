//! Fedwire client: speaks ISO 20022 over HTTP to the Fedwire endpoint (in
//! this project, the `fedsim` simulator).
//!
//! Mapping of transport results to outcomes is the part that matters:
//! - connection refused or `503`: the message was not taken. Reported as an
//!   error; the worker still treats it as unknown, because a refused
//!   connection on one attempt does not prove an earlier attempt failed.
//! - timeout, dropped connection or any other `5xx`: **unknown**. The wire
//!   may have settled. Resolve with [`Rail::query`] (pacs.028).
//! - `200` with a pacs.002: accepted and settled (`ACSC`) or rejected (`RJCT`).

use crate::iso20022::{CreditTransfer, Pacs002, Pacs004, Pacs008, Pacs028, TxSts};
use crate::{Beneficiary, Instruction, Rail, RailError, RailStatus, SubmitOutcome};
use chrono::Utc;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct FedwireConfig {
    pub base_url: String,
    /// Our own ABA routing number (instructing agent).
    pub our_routing: String,
    pub timeout: Duration,
}

pub struct FedwireHttp {
    cfg: FedwireConfig,
    http: reqwest::Client,
}

impl FedwireHttp {
    pub fn new(cfg: FedwireConfig) -> Result<Self, RailError> {
        let http = reqwest::Client::builder()
            .timeout(cfg.timeout)
            .build()
            .map_err(|e| RailError::Unavailable(e.to_string()))?;
        Ok(Self { cfg, http })
    }

    /// Deterministic UETR (a UUID) for a payment, so a resend carries the
    /// same end-to-end reference as the original.
    pub fn uetr(message_id: &str) -> String {
        uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, message_id.as_bytes()).to_string()
    }

    pub fn build_pacs008(&self, ix: &Instruction) -> Result<Pacs008, RailError> {
        let Beneficiary::BankAccount {
            name,
            routing_number,
            account_number,
        } = &ix.beneficiary
        else {
            return Err(RailError::Invalid("Fedwire needs a bank account".into()));
        };
        let value_date = ix.value_date.unwrap_or_else(|| Utc::now().date_naive());
        let uetr = Self::uetr(&ix.message_id);
        Ok(Pacs008::new(&CreditTransfer {
            message_id: &ix.message_id,
            end_to_end_id: ix.payment.as_str(),
            uetr: &uetr,
            amount_minor: ix.amount.minor(),
            value_date,
            created: Utc::now(),
            debtor_name: &ix.originator_name,
            debtor_agent_routing: &self.cfg.our_routing,
            creditor_agent_routing: routing_number,
            creditor_name: name,
            creditor_account: account_number,
            remittance: ix.remittance.as_deref(),
        }))
    }

    async fn post_xml(
        &self,
        path: &str,
        body: String,
    ) -> Result<reqwest::Response, reqwest::Error> {
        self.http
            .post(format!("{}{path}", self.cfg.base_url))
            .header("content-type", "application/xml")
            .body(body)
            .send()
            .await
    }

    /// Send settled funds back to the originating bank (pacs.004). `return_id`
    /// is deterministic per inbound transfer, so a resend is deduped; status
    /// is queried with [`Rail::query`] on the same ID. `note` goes to the
    /// other bank: never put an internal or compliance reason in it.
    pub async fn send_return(
        &self,
        return_id: &str,
        original_imad: &str,
        amount_minor: i64,
        note: &str,
    ) -> Result<SubmitOutcome, RailError> {
        // MS03: "reason not specified", the neutral ISO 20022 return code.
        let xml = Pacs004::new(
            return_id,
            original_imad,
            amount_minor,
            Utc::now().date_naive(),
            Utc::now(),
            "MS03",
            note,
        )
        .to_xml()
        .map_err(|e| RailError::Invalid(e.to_string()))?;
        let resp = match self.post_xml("/fedwire/returns", xml).await {
            Ok(r) => r,
            Err(e) if e.is_connect() => return Err(RailError::Unavailable(e.to_string())),
            Err(_) => return Ok(SubmitOutcome::Unknown),
        };
        match resp.status().as_u16() {
            200 => {}
            503 => return Err(RailError::Unavailable("503 from Fedwire".into())),
            _ => return Ok(SubmitOutcome::Unknown),
        }
        let Ok(body) = resp.text().await else {
            return Ok(SubmitOutcome::Unknown);
        };
        let Ok(report) = Pacs002::from_xml(&body) else {
            return Ok(SubmitOutcome::Unknown);
        };
        Ok(match report.status().tx_sts {
            TxSts::ACSC => SubmitOutcome::Accepted {
                rail_ref: report.status().clr_sys_ref.clone().unwrap_or_default(),
            },
            TxSts::RJCT => SubmitOutcome::Rejected {
                reason: reason_of(&report),
            },
            TxSts::PDNG => SubmitOutcome::Unknown,
        })
    }

    /// The day's account statement from the Fed, for reconciliation.
    pub async fn statement(&self) -> Result<serde_json::Value, RailError> {
        let r = self
            .http
            .get(format!("{}/fedwire/statement", self.cfg.base_url))
            .send()
            .await
            .map_err(|e| RailError::Unavailable(e.to_string()))?;
        if !r.status().is_success() {
            return Err(RailError::Unavailable(format!("statement: {}", r.status())));
        }
        r.json()
            .await
            .map_err(|e| RailError::Unavailable(e.to_string()))
    }
}

fn reason_of(p: &Pacs002) -> String {
    p.status()
        .sts_rsn_inf
        .as_ref()
        .map(|s| match &s.addtl_inf {
            Some(info) => format!("{}: {info}", s.rsn.cd),
            None => s.rsn.cd.clone(),
        })
        .unwrap_or_else(|| "rejected".into())
}

#[async_trait::async_trait]
impl Rail for FedwireHttp {
    async fn submit(&self, ix: &Instruction) -> Result<SubmitOutcome, RailError> {
        let xml = self
            .build_pacs008(ix)?
            .to_xml()
            .map_err(|e| RailError::Invalid(e.to_string()))?;
        let resp = match self.post_xml("/fedwire/messages", xml).await {
            Ok(r) => r,
            Err(e) if e.is_connect() => return Err(RailError::Unavailable(e.to_string())),
            // Timeout or connection dropped mid-request: it may have landed.
            Err(_) => return Ok(SubmitOutcome::Unknown),
        };
        match resp.status().as_u16() {
            200 => {}
            503 => return Err(RailError::Unavailable("503 from Fedwire".into())),
            _ => return Ok(SubmitOutcome::Unknown),
        }
        let Ok(body) = resp.text().await else {
            return Ok(SubmitOutcome::Unknown);
        };
        let Ok(report) = Pacs002::from_xml(&body) else {
            return Ok(SubmitOutcome::Unknown);
        };
        Ok(match report.status().tx_sts {
            TxSts::ACSC => SubmitOutcome::Accepted {
                rail_ref: report.status().clr_sys_ref.clone().unwrap_or_default(),
            },
            TxSts::RJCT => SubmitOutcome::Rejected {
                reason: reason_of(&report),
            },
            TxSts::PDNG => SubmitOutcome::Unknown,
        })
    }

    async fn query(&self, message_id: &str) -> Result<RailStatus, RailError> {
        let req = Pacs028::new(&format!("qry_{message_id}"), Utc::now(), message_id)
            .to_xml()
            .map_err(|e| RailError::Invalid(e.to_string()))?;
        let resp = self
            .post_xml("/fedwire/status", req)
            .await
            .map_err(|e| RailError::Unavailable(e.to_string()))?;
        match resp.status().as_u16() {
            200 => {}
            404 => return Ok(RailStatus::NotFound),
            s => return Err(RailError::Unavailable(format!("status query: {s}"))),
        }
        let body = resp
            .text()
            .await
            .map_err(|e| RailError::Unavailable(e.to_string()))?;
        let report = Pacs002::from_xml(&body).map_err(|e| RailError::Unavailable(e.to_string()))?;
        let rail_ref = report.status().clr_sys_ref.clone().unwrap_or_default();
        Ok(match report.status().tx_sts {
            TxSts::ACSC => RailStatus::Settled { rail_ref },
            TxSts::PDNG => RailStatus::Pending { rail_ref },
            TxSts::RJCT => RailStatus::Rejected {
                reason: reason_of(&report),
            },
        })
    }
}
