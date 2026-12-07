//! Sanctions screening.
//!
//! Loads a list in the OFAC SDN CSV format (`ent_num, SDN_Name, SDN_Type,
//! Program, ..., Remarks`, no header, `-0-` for empty) and screens names and
//! wallet addresses against it.
//!
//! Name matching is deliberately conservative: it is the *first* line of a
//! compliance process, so a false positive costs a human review while a false
//! negative can cost the charter. Any score at or above the threshold sends
//! the payment to manual review; it never blocks automatically.
//!
//! Matching normalizes both names (transliterate to ASCII, lowercase, drop
//! punctuation and corporate suffixes), then takes the best of:
//! - Jaro-Winkler similarity of the sorted token strings (catches reordering:
//!   "PERSON, Example" vs "Example Person"), and
//! - token coverage: the share of the listed name's tokens that fuzzily match
//!   some token in the screened name (catches extra middle names or words).

use serde::Serialize;
use std::collections::BTreeSet;
use std::io::Read;

/// Default threshold for a potential match.
pub const DEFAULT_THRESHOLD: f64 = 0.90;

/// Per-token similarity needed for a token to count as matched.
const TOKEN_MATCH: f64 = 0.92;

/// Words that carry no identity and differ between spellings of one entity.
const NOISE: &[&str] = &[
    "the",
    "of",
    "and",
    "llc",
    "ltd",
    "limited",
    "inc",
    "incorporated",
    "co",
    "company",
    "corp",
    "corporation",
    "sa",
    "ag",
    "gmbh",
    "plc",
    "jsc",
    "ojsc",
    "pjsc",
    "fze",
    "fzco",
    "bv",
    "nv",
];

#[derive(Debug, thiserror::Error)]
pub enum ScreeningError {
    #[error("reading sanctions list: {0}")]
    Csv(#[from] csv::Error),
}

#[derive(Debug, Clone, Serialize)]
pub struct ListEntry {
    pub uid: String,
    pub name: String,
    pub program: String,
    #[serde(skip)]
    tokens: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Hit {
    pub uid: String,
    pub listed_name: String,
    pub program: String,
    /// Similarity in [0, 1].
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Decision {
    Clear,
    /// Needs a human decision. Hits are sorted by score, best first.
    PotentialMatch {
        hits: Vec<Hit>,
    },
}

impl Decision {
    pub fn is_clear(&self) -> bool {
        matches!(self, Decision::Clear)
    }
}

#[derive(Debug, Clone, Default)]
pub struct SanctionsList {
    entries: Vec<ListEntry>,
    /// Lowercased 0x addresses found in "Digital Currency Address" remarks.
    addresses: BTreeSet<String>,
    threshold: f64,
}

impl SanctionsList {
    /// Parse an SDN-format CSV. Rows whose first field is not numeric (e.g. a
    /// header line) are skipped.
    pub fn from_sdn_csv(reader: impl Read) -> Result<Self, ScreeningError> {
        let mut rdr = csv::ReaderBuilder::new()
            .has_headers(false)
            .flexible(true)
            .from_reader(reader);
        let mut list = SanctionsList {
            threshold: DEFAULT_THRESHOLD,
            ..Default::default()
        };
        for row in rdr.records() {
            let row = row?;
            let field = |i: usize| {
                row.get(i)
                    .map(str::trim)
                    .filter(|s| *s != "-0-" && !s.is_empty())
                    .unwrap_or("")
                    .to_owned()
            };
            let uid = field(0);
            if uid.is_empty() || !uid.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let name = field(1);
            if name.is_empty() {
                continue;
            }
            list.addresses
                .extend(digital_currency_addresses(&field(11)));
            list.entries.push(ListEntry {
                tokens: tokens(&name),
                uid,
                name,
                program: field(3),
            });
        }
        Ok(list)
    }

    pub fn with_threshold(mut self, threshold: f64) -> Self {
        self.threshold = threshold;
        self
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn address_count(&self) -> usize {
        self.addresses.len()
    }

    /// Screen a person or entity name.
    pub fn screen_name(&self, name: &str) -> Decision {
        let query = tokens(name);
        if query.is_empty() {
            return Decision::Clear;
        }
        let mut hits: Vec<Hit> = self
            .entries
            .iter()
            .filter_map(|e| {
                let score = similarity(&query, &e.tokens);
                (score >= self.threshold).then(|| Hit {
                    uid: e.uid.clone(),
                    listed_name: e.name.clone(),
                    program: e.program.clone(),
                    score,
                })
            })
            .collect();
        if hits.is_empty() {
            return Decision::Clear;
        }
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        hits.truncate(5);
        Decision::PotentialMatch { hits }
    }

    /// Screen a wallet address (exact match, case-insensitive).
    pub fn screen_address(&self, address: &str) -> Decision {
        let a = address.trim().to_ascii_lowercase();
        if self.addresses.contains(&a) {
            Decision::PotentialMatch {
                hits: vec![Hit {
                    uid: "address".into(),
                    listed_name: a,
                    program: "digital currency address".into(),
                    score: 1.0,
                }],
            }
        } else {
            Decision::Clear
        }
    }
}

fn tokens(name: &str) -> Vec<String> {
    deunicode::deunicode(name)
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty() && !NOISE.contains(t))
        .map(str::to_owned)
        .collect()
}

fn similarity(query: &[String], listed: &[String]) -> f64 {
    if listed.is_empty() {
        return 0.0;
    }
    let sorted = |ts: &[String]| {
        let mut v = ts.to_vec();
        v.sort();
        v.join(" ")
    };
    let whole = strsim::jaro_winkler(&sorted(query), &sorted(listed));

    // Coverage only for multi-token listed names, so a single common word
    // ("trading") cannot match everything containing it.
    let coverage = if listed.len() >= 2 {
        let matched = listed
            .iter()
            .filter(|l| {
                query
                    .iter()
                    .any(|q| strsim::jaro_winkler(q, l) >= TOKEN_MATCH)
            })
            .count();
        matched as f64 / listed.len() as f64
    } else {
        0.0
    };
    whole.max(coverage)
}

/// Extract 0x addresses from SDN remarks such as
/// `Digital Currency Address - ETH 0xabc...; Digital Currency Address - USDC 0xdef...`.
fn digital_currency_addresses(remarks: &str) -> Vec<String> {
    remarks
        .split(';')
        .filter(|part| part.contains("Digital Currency Address"))
        .flat_map(|part| part.split_whitespace())
        .map(|w| w.trim_matches(|c: char| !c.is_ascii_alphanumeric()))
        .filter(|w| {
            w.len() == 42 && w.starts_with("0x") && w[2..].chars().all(|c| c.is_ascii_hexdigit())
        })
        .map(str::to_ascii_lowercase)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = include_str!("../../../data/sanctions-sample.csv");

    fn list() -> SanctionsList {
        SanctionsList::from_sdn_csv(SAMPLE.as_bytes()).expect("sample parses")
    }

    #[test]
    fn loads_entries_and_addresses() {
        let l = list();
        assert!(l.len() >= 4);
        assert_eq!(l.address_count(), 2);
    }

    #[test]
    fn exact_and_reordered_names_match() {
        let l = list();
        assert!(!l.screen_name("TESTLAND MARITIME FRONT COMPANY").is_clear());
        assert!(!l.screen_name("Testland Maritime Front Co.").is_clear());
        assert!(!l.screen_name("Sanctioned Person Example").is_clear());
        assert!(!l.screen_name("Sanctioned Q. Person-Example").is_clear());
    }

    #[test]
    fn misspelling_and_diacritics_match() {
        let l = list();
        assert!(!l.screen_name("Testlánd Maritme Front").is_clear());
    }

    #[test]
    fn unrelated_names_are_clear() {
        let l = list();
        for n in [
            "Acme Payroll Services",
            "Jane Smith",
            "Northwind Traders",
            "",
        ] {
            assert!(l.screen_name(n).is_clear(), "{n}");
        }
    }

    #[test]
    fn single_common_word_does_not_match() {
        let l = list();
        assert!(l.screen_name("Maritime Insurance Brokers").is_clear());
    }

    #[test]
    fn addresses_match_case_insensitively() {
        let l = list();
        assert!(!l
            .screen_address("0x1111111111111111111111111111111111111111")
            .is_clear());
        assert!(!l
            .screen_address("0xABCDEF0000000000000000000000000000000001")
            .is_clear());
        assert!(l
            .screen_address("0x2222222222222222222222222222222222222222")
            .is_clear());
    }
}
