//! A small, faithful subset of the ISO 20022 messages Fedwire uses.
//!
//! - `pacs.008` FI-to-FI customer credit transfer (send a wire)
//! - `pacs.002` payment status report (accepted and settled, rejected, pending)
//! - `pacs.028` payment status request (ask about a message after a timeout)
//! - `pacs.004` payment return (send settled funds back, linked to the original)
//!
//! Element names and order follow the schemas; optional elements the core
//! never sets are left out. Amounts are decimal strings ("1050.25"), parsed
//! into integer minor units without ever going through floating point.

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use quick_xml::de::from_str;
use quick_xml::se::to_string;
use serde::{Deserialize, Serialize};

pub const PACS_008: &str = "urn:iso:std:iso:20022:tech:xsd:pacs.008.001.08";
pub const PACS_002: &str = "urn:iso:std:iso:20022:tech:xsd:pacs.002.001.10";
pub const PACS_028: &str = "urn:iso:std:iso:20022:tech:xsd:pacs.028.001.03";
pub const PACS_004: &str = "urn:iso:std:iso:20022:tech:xsd:pacs.004.001.09";

#[derive(Debug, thiserror::Error)]
pub enum IsoError {
    #[error("xml: {0}")]
    De(#[from] quick_xml::DeError),
    #[error("xml: {0}")]
    Se(#[from] quick_xml::SeError),
    #[error("invalid amount {0:?}")]
    Amount(String),
}

// ------------------------------------------------------------ shared pieces

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClrSysMmbId {
    #[serde(rename = "MmbId")]
    pub mmb_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinInstnId {
    #[serde(rename = "ClrSysMmbId")]
    pub clr_sys_mmb_id: ClrSysMmbId,
}

/// A bank, identified by its ABA routing number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    #[serde(rename = "FinInstnId")]
    pub fin_instn_id: FinInstnId,
}

impl Agent {
    pub fn aba(routing: &str) -> Self {
        Self {
            fin_instn_id: FinInstnId {
                clr_sys_mmb_id: ClrSysMmbId {
                    mmb_id: routing.to_owned(),
                },
            },
        }
    }
    pub fn routing(&self) -> &str {
        &self.fin_instn_id.clr_sys_mmb_id.mmb_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Party {
    #[serde(rename = "Nm")]
    pub nm: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Othr {
    #[serde(rename = "Id")]
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcctId {
    #[serde(rename = "Othr")]
    pub othr: Othr,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    #[serde(rename = "Id")]
    pub id: AcctId,
}

impl Account {
    pub fn number(n: &str) -> Self {
        Self {
            id: AcctId {
                othr: Othr { id: n.to_owned() },
            },
        }
    }
    pub fn as_str(&self) -> &str {
        &self.id.othr.id
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Amount {
    #[serde(rename = "@Ccy")]
    pub ccy: String,
    #[serde(rename = "$text")]
    pub value: String,
}

// ----------------------------------------------------------------- pacs.008

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SttlmInf {
    #[serde(rename = "SttlmMtd")]
    pub sttlm_mtd: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrpHdr008 {
    #[serde(rename = "MsgId")]
    pub msg_id: String,
    #[serde(rename = "CreDtTm")]
    pub cre_dt_tm: String,
    #[serde(rename = "NbOfTxs")]
    pub nb_of_txs: String,
    #[serde(rename = "SttlmInf")]
    pub sttlm_inf: SttlmInf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PmtId {
    #[serde(rename = "InstrId")]
    pub instr_id: String,
    #[serde(rename = "EndToEndId")]
    pub end_to_end_id: String,
    #[serde(rename = "UETR")]
    pub uetr: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RmtInf {
    #[serde(rename = "Ustrd")]
    pub ustrd: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdtTrfTxInf {
    #[serde(rename = "PmtId")]
    pub pmt_id: PmtId,
    #[serde(rename = "IntrBkSttlmAmt")]
    pub intr_bk_sttlm_amt: Amount,
    #[serde(rename = "IntrBkSttlmDt")]
    pub intr_bk_sttlm_dt: String,
    #[serde(rename = "ChrgBr")]
    pub chrg_br: String,
    #[serde(rename = "InstgAgt")]
    pub instg_agt: Agent,
    #[serde(rename = "InstdAgt")]
    pub instd_agt: Agent,
    #[serde(rename = "Dbtr")]
    pub dbtr: Party,
    #[serde(rename = "DbtrAgt")]
    pub dbtr_agt: Agent,
    #[serde(rename = "CdtrAgt")]
    pub cdtr_agt: Agent,
    #[serde(rename = "Cdtr")]
    pub cdtr: Party,
    #[serde(rename = "CdtrAcct")]
    pub cdtr_acct: Account,
    #[serde(rename = "RmtInf", skip_serializing_if = "Option::is_none", default)]
    pub rmt_inf: Option<RmtInf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FIToFICstmrCdtTrf {
    #[serde(rename = "GrpHdr")]
    pub grp_hdr: GrpHdr008,
    #[serde(rename = "CdtTrfTxInf")]
    pub cdt_trf_tx_inf: CdtTrfTxInf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename = "Document")]
pub struct Pacs008 {
    #[serde(rename = "@xmlns")]
    pub xmlns: String,
    #[serde(rename = "FIToFICstmrCdtTrf")]
    pub transfer: FIToFICstmrCdtTrf,
}

/// The fields the core fills in for an outbound customer wire.
#[derive(Debug, Clone)]
pub struct CreditTransfer<'a> {
    pub message_id: &'a str,
    pub end_to_end_id: &'a str,
    pub uetr: &'a str,
    pub amount_minor: i64,
    pub value_date: NaiveDate,
    pub created: DateTime<Utc>,
    pub debtor_name: &'a str,
    pub debtor_agent_routing: &'a str,
    pub creditor_agent_routing: &'a str,
    pub creditor_name: &'a str,
    pub creditor_account: &'a str,
    pub remittance: Option<&'a str>,
}

impl Pacs008 {
    pub fn new(t: &CreditTransfer<'_>) -> Self {
        Self {
            xmlns: PACS_008.into(),
            transfer: FIToFICstmrCdtTrf {
                grp_hdr: GrpHdr008 {
                    msg_id: t.message_id.into(),
                    cre_dt_tm: t.created.to_rfc3339_opts(SecondsFormat::Secs, true),
                    nb_of_txs: "1".into(),
                    sttlm_inf: SttlmInf {
                        sttlm_mtd: "CLRG".into(),
                    },
                },
                cdt_trf_tx_inf: CdtTrfTxInf {
                    pmt_id: PmtId {
                        instr_id: t.message_id.into(),
                        end_to_end_id: t.end_to_end_id.into(),
                        uetr: t.uetr.into(),
                    },
                    intr_bk_sttlm_amt: Amount {
                        ccy: "USD".into(),
                        value: format_minor(t.amount_minor, 2),
                    },
                    intr_bk_sttlm_dt: t.value_date.to_string(),
                    chrg_br: "SLEV".into(),
                    instg_agt: Agent::aba(t.debtor_agent_routing),
                    instd_agt: Agent::aba(t.creditor_agent_routing),
                    dbtr: Party {
                        nm: t.debtor_name.into(),
                    },
                    dbtr_agt: Agent::aba(t.debtor_agent_routing),
                    cdtr_agt: Agent::aba(t.creditor_agent_routing),
                    cdtr: Party {
                        nm: t.creditor_name.into(),
                    },
                    cdtr_acct: Account::number(t.creditor_account),
                    rmt_inf: t.remittance.map(|r| RmtInf { ustrd: r.into() }),
                },
            },
        }
    }

    pub fn to_xml(&self) -> Result<String, IsoError> {
        Ok(to_string(self)?)
    }

    pub fn from_xml(s: &str) -> Result<Self, IsoError> {
        Ok(from_str(s)?)
    }

    pub fn tx(&self) -> &CdtTrfTxInf {
        &self.transfer.cdt_trf_tx_inf
    }

    pub fn amount_minor(&self) -> Result<i64, IsoError> {
        parse_minor(&self.tx().intr_bk_sttlm_amt.value, 2)
    }
}

// ----------------------------------------------------------------- pacs.002

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrpHdr {
    #[serde(rename = "MsgId")]
    pub msg_id: String,
    #[serde(rename = "CreDtTm")]
    pub cre_dt_tm: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rsn {
    #[serde(rename = "Cd")]
    pub cd: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StsRsnInf {
    #[serde(rename = "Rsn")]
    pub rsn: Rsn,
    #[serde(rename = "AddtlInf", skip_serializing_if = "Option::is_none", default)]
    pub addtl_inf: Option<String>,
}

/// `ACSC` accepted and settled, `RJCT` rejected, `PDNG` pending.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TxSts {
    ACSC,
    RJCT,
    PDNG,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxInfAndSts {
    #[serde(rename = "OrgnlInstrId")]
    pub orgnl_instr_id: String,
    #[serde(rename = "OrgnlEndToEndId")]
    pub orgnl_end_to_end_id: String,
    #[serde(rename = "TxSts")]
    pub tx_sts: TxSts,
    #[serde(rename = "StsRsnInf", skip_serializing_if = "Option::is_none", default)]
    pub sts_rsn_inf: Option<StsRsnInf>,
    /// The Fed's reference for a settled wire (IMAD).
    #[serde(rename = "ClrSysRef", skip_serializing_if = "Option::is_none", default)]
    pub clr_sys_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FIToFIPmtStsRpt {
    #[serde(rename = "GrpHdr")]
    pub grp_hdr: GrpHdr,
    #[serde(rename = "TxInfAndSts")]
    pub tx_inf_and_sts: TxInfAndSts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename = "Document")]
pub struct Pacs002 {
    #[serde(rename = "@xmlns")]
    pub xmlns: String,
    #[serde(rename = "FIToFIPmtStsRpt")]
    pub report: FIToFIPmtStsRpt,
}

impl Pacs002 {
    pub fn new(
        report_id: &str,
        created: DateTime<Utc>,
        instr_id: &str,
        end_to_end_id: &str,
        status: TxSts,
        reason: Option<(&str, &str)>,
        imad: Option<&str>,
    ) -> Self {
        Self {
            xmlns: PACS_002.into(),
            report: FIToFIPmtStsRpt {
                grp_hdr: GrpHdr {
                    msg_id: report_id.into(),
                    cre_dt_tm: created.to_rfc3339_opts(SecondsFormat::Secs, true),
                },
                tx_inf_and_sts: TxInfAndSts {
                    orgnl_instr_id: instr_id.into(),
                    orgnl_end_to_end_id: end_to_end_id.into(),
                    tx_sts: status,
                    sts_rsn_inf: reason.map(|(cd, info)| StsRsnInf {
                        rsn: Rsn { cd: cd.into() },
                        addtl_inf: Some(info.into()),
                    }),
                    clr_sys_ref: imad.map(Into::into),
                },
            },
        }
    }

    pub fn to_xml(&self) -> Result<String, IsoError> {
        Ok(to_string(self)?)
    }

    pub fn from_xml(s: &str) -> Result<Self, IsoError> {
        Ok(from_str(s)?)
    }

    pub fn status(&self) -> &TxInfAndSts {
        &self.report.tx_inf_and_sts
    }
}

// ----------------------------------------------------------------- pacs.028

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxInf028 {
    #[serde(rename = "OrgnlInstrId")]
    pub orgnl_instr_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FIToFIPmtStsReq {
    #[serde(rename = "GrpHdr")]
    pub grp_hdr: GrpHdr,
    #[serde(rename = "TxInf")]
    pub tx_inf: TxInf028,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename = "Document")]
pub struct Pacs028 {
    #[serde(rename = "@xmlns")]
    pub xmlns: String,
    #[serde(rename = "FIToFIPmtStsReq")]
    pub request: FIToFIPmtStsReq,
}

impl Pacs028 {
    pub fn new(request_id: &str, created: DateTime<Utc>, instr_id: &str) -> Self {
        Self {
            xmlns: PACS_028.into(),
            request: FIToFIPmtStsReq {
                grp_hdr: GrpHdr {
                    msg_id: request_id.into(),
                    cre_dt_tm: created.to_rfc3339_opts(SecondsFormat::Secs, true),
                },
                tx_inf: TxInf028 {
                    orgnl_instr_id: instr_id.into(),
                },
            },
        }
    }

    pub fn to_xml(&self) -> Result<String, IsoError> {
        Ok(to_string(self)?)
    }

    pub fn from_xml(s: &str) -> Result<Self, IsoError> {
        Ok(from_str(s)?)
    }
}

// ----------------------------------------------------------------- pacs.004

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtrRsnInf {
    #[serde(rename = "Rsn")]
    pub rsn: Rsn,
    #[serde(rename = "AddtlInf", skip_serializing_if = "Option::is_none", default)]
    pub addtl_inf: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxInf004 {
    /// Unique ID of the return itself (the sender's dedupe key).
    #[serde(rename = "RtrId")]
    pub rtr_id: String,
    /// The message being returned (its IMAD, or our original message ID).
    #[serde(rename = "OrgnlInstrId")]
    pub orgnl_instr_id: String,
    #[serde(rename = "RtrdIntrBkSttlmAmt")]
    pub rtrd_intr_bk_sttlm_amt: Amount,
    #[serde(rename = "IntrBkSttlmDt")]
    pub intr_bk_sttlm_dt: String,
    #[serde(rename = "RtrRsnInf")]
    pub rtr_rsn_inf: RtrRsnInf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PmtRtr {
    #[serde(rename = "GrpHdr")]
    pub grp_hdr: GrpHdr008,
    #[serde(rename = "TxInf")]
    pub tx_inf: TxInf004,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename = "Document")]
pub struct Pacs004 {
    #[serde(rename = "@xmlns")]
    pub xmlns: String,
    #[serde(rename = "PmtRtr")]
    pub ret: PmtRtr,
}

impl Pacs004 {
    pub fn new(
        return_id: &str,
        original: &str,
        amount_minor: i64,
        value_date: NaiveDate,
        created: DateTime<Utc>,
        reason_code: &str,
        reason: &str,
    ) -> Self {
        Self {
            xmlns: PACS_004.into(),
            ret: PmtRtr {
                grp_hdr: GrpHdr008 {
                    msg_id: return_id.into(),
                    cre_dt_tm: created.to_rfc3339_opts(SecondsFormat::Secs, true),
                    nb_of_txs: "1".into(),
                    sttlm_inf: SttlmInf {
                        sttlm_mtd: "CLRG".into(),
                    },
                },
                tx_inf: TxInf004 {
                    rtr_id: return_id.into(),
                    orgnl_instr_id: original.into(),
                    rtrd_intr_bk_sttlm_amt: Amount {
                        ccy: "USD".into(),
                        value: format_minor(amount_minor, 2),
                    },
                    intr_bk_sttlm_dt: value_date.to_string(),
                    rtr_rsn_inf: RtrRsnInf {
                        rsn: Rsn {
                            cd: reason_code.into(),
                        },
                        addtl_inf: Some(reason.into()),
                    },
                },
            },
        }
    }

    pub fn to_xml(&self) -> Result<String, IsoError> {
        Ok(to_string(self)?)
    }

    pub fn from_xml(s: &str) -> Result<Self, IsoError> {
        Ok(from_str(s)?)
    }

    pub fn amount_minor(&self) -> Result<i64, IsoError> {
        parse_minor(&self.ret.tx_inf.rtrd_intr_bk_sttlm_amt.value, 2)
    }
}

// ------------------------------------------------------------------ amounts

/// Format integer minor units as a decimal string: (105025, 2) -> "1050.25".
pub fn format_minor(minor: i64, decimals: u32) -> String {
    let scale = 10u64.pow(decimals);
    let sign = if minor < 0 { "-" } else { "" };
    let abs = minor.unsigned_abs();
    format!(
        "{sign}{}.{:0width$}",
        abs / scale,
        abs % scale,
        width = decimals as usize
    )
}

/// Parse a non-negative decimal string into minor units, exactly.
/// Rejects signs, exponents, more fractional digits than `decimals`, and overflow.
pub fn parse_minor(s: &str, decimals: u32) -> Result<i64, IsoError> {
    let bad = || IsoError::Amount(s.to_owned());
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    if int.is_empty()
        || (s.contains('.') && frac.is_empty())
        || !int.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
        || frac.len() > decimals as usize
    {
        return Err(bad());
    }
    let scale = 10i64.pow(decimals);
    let int: i64 = int.parse().map_err(|_| bad())?;
    let mut frac_minor: i64 = if frac.is_empty() {
        0
    } else {
        frac.parse().map_err(|_| bad())?
    };
    for _ in frac.len()..decimals as usize {
        frac_minor *= 10;
    }
    int.checked_mul(scale)
        .and_then(|v| v.checked_add(frac_minor))
        .ok_or_else(bad)
}

/// ABA routing number checksum: 3*(d1+d4+d7) + 7*(d2+d5+d8) + (d3+d6+d9) ≡ 0 (mod 10).
pub fn valid_aba(routing: &str) -> bool {
    let d: Vec<u32> = routing.chars().filter_map(|c| c.to_digit(10)).collect();
    if routing.len() != 9 || d.len() != 9 {
        return false;
    }
    let sum = 3 * (d[0] + d[3] + d[6]) + 7 * (d[1] + d[4] + d[7]) + (d[2] + d[5] + d[8]);
    sum.is_multiple_of(10)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Pacs008 {
        Pacs008::new(&CreditTransfer {
            message_id: "msg_pay_1",
            end_to_end_id: "pay_1",
            uetr: "8a562c67-ca16-48ba-b074-65581be6f001",
            amount_minor: 105_025,
            value_date: NaiveDate::from_ymd_opt(2026, 12, 7).expect("date"),
            created: DateTime::from_timestamp(1_796_000_000, 0).expect("ts"),
            debtor_name: "Acme & Sons <Treasury>",
            debtor_agent_routing: "021000021",
            creditor_agent_routing: "026009593",
            creditor_name: "Beneficiary Corp",
            creditor_account: "123456789",
            remittance: Some("invoice 42"),
        })
    }

    #[test]
    fn pacs008_round_trips_and_escapes() {
        let m = sample();
        let xml = m.to_xml().expect("serialize");
        assert!(xml.starts_with("<Document xmlns=\"urn:iso:std:iso:20022:tech:xsd:pacs.008"));
        assert!(xml.contains("<IntrBkSttlmAmt Ccy=\"USD\">1050.25</IntrBkSttlmAmt>"));
        assert!(xml.contains("Acme &amp; Sons &lt;Treasury&gt;"));
        let back = Pacs008::from_xml(&xml).expect("parse");
        assert_eq!(back, m);
        assert_eq!(back.amount_minor().expect("amount"), 105_025);
    }

    #[test]
    fn pacs002_round_trips() {
        let now = DateTime::from_timestamp(1_796_000_000, 0).expect("ts");
        let r = Pacs002::new(
            "rpt_1",
            now,
            "msg_pay_1",
            "pay_1",
            TxSts::RJCT,
            Some(("AC03", "invalid creditor account")),
            None,
        );
        let back = Pacs002::from_xml(&r.to_xml().expect("xml")).expect("parse");
        assert_eq!(back.status().tx_sts, TxSts::RJCT);
        assert_eq!(
            back.status()
                .sts_rsn_inf
                .as_ref()
                .map(|s| s.rsn.cd.as_str()),
            Some("AC03")
        );
    }

    #[test]
    fn pacs004_round_trips() {
        let r = Pacs004::new(
            "ret_inb_1",
            "20261207TSRASIM1000001",
            7_500,
            NaiveDate::from_ymd_opt(2026, 12, 7).expect("date"),
            DateTime::from_timestamp(1_796_000_000, 0).expect("ts"),
            "NARR",
            "beneficiary unknown",
        );
        let back = Pacs004::from_xml(&r.to_xml().expect("xml")).expect("parse");
        assert_eq!(back, r);
        assert_eq!(back.amount_minor().expect("amount"), 7_500);
    }

    #[test]
    fn amounts_are_exact() {
        assert_eq!(parse_minor("10.5", 2).ok(), Some(1050));
        assert_eq!(parse_minor("10", 2).ok(), Some(1000));
        assert_eq!(parse_minor("0.01", 2).ok(), Some(1));
        for bad in [
            "",
            ".5",
            "1.234",
            "-1.00",
            "1e3",
            "1,000.00",
            "99999999999999999999",
        ] {
            assert!(parse_minor(bad, 2).is_err(), "{bad}");
        }
        assert_eq!(format_minor(105_025, 2), "1050.25");
        assert_eq!(format_minor(7, 2), "0.07");
    }

    #[test]
    fn aba_checksum() {
        assert!(valid_aba("021000021"));
        assert!(valid_aba("026009593"));
        assert!(!valid_aba("021000022"));
        assert!(!valid_aba("12345"));
    }
}
