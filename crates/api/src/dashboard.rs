//! The demo dashboard: one page that shows the whole system working.
//!
//! It is turned on with `TESSERA_DASHBOARD=on` and is meant for local demos.
//! The page itself is static HTML and JavaScript. It calls the normal API with
//! the admin token (which the visitor types in, or the demo script passes in
//! the URL fragment, which browsers never send to a server) and with the API
//! key of a demo client it creates for itself.
//!
//! Two helpers exist only for the dashboard: `GET /internal/status` reports
//! whether each dependency is reachable, and `POST /internal/demo/fed/{action}`
//! forwards a scenario to the Fedwire simulator (send a wire in, change its
//! fault settings, or have a beneficiary bank return a wire), so the page does
//! not need to talk to the simulator directly.

use crate::http::{Admin, ApiError, HttpResult};
use crate::AppState;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

const PAGE: &str = include_str!("dashboard.html");

fn disabled() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "invalid_request_error",
        "resource_missing",
        "The dashboard is turned off. Start Tessera with TESSERA_DASHBOARD=on.",
        None,
    )
}

/// `GET /dashboard`: the page. No data is embedded in it.
pub async fn page(State(st): State<AppState>) -> Response {
    if st.dashboard_fed_url.is_none() {
        return disabled().into_response();
    }
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
                 connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'",
            ),
        ],
        PAGE,
    )
        .into_response()
}

/// `GET /internal/status`: is each dependency reachable right now?
pub async fn status(State(st): State<AppState>, _: Admin) -> HttpResult<Json<Value>> {
    let db = sqlx::query_scalar::<_, i32>("SELECT 1")
        .fetch_one(st.store.pool())
        .await
        .is_ok();
    let fed = match &st.rails.fedwire_http {
        Some(f) => f.statement().await.is_ok(),
        None => false,
    };
    static CHAIN: tokio::sync::Mutex<Option<(std::time::Instant, Value)>> =
        tokio::sync::Mutex::const_new(None);
    let mut cache = CHAIN.lock().await;
    let fresh = cache
        .as_ref()
        .filter(|(at, v)| {
            at.elapsed() < std::time::Duration::from_secs(10) && v["reachable"] == true
        })
        .map(|(_, v)| v.clone());
    let chain = if let Some(v) = fresh {
        v
    } else {
        match &st.rails.base_vault {
            Some(c) => match c.block_number().await {
                Ok(b) => json!({
                    "enabled": true,
                    "reachable": true,
                    "block": b,
                    "operator": format!("{:#x}", c.operator()),
                    "vault": c.vault_address(),
                    "token": c.token().await.ok().map(|t| format!("{t:#x}")),
                    "demo_funder": st.demo_funder.as_ref().map(|f| json!({
                        "address": f.address,
                        "deposit_cents": f.deposit_cents,
                    })),
                }),
                Err(_) => json!({ "enabled": true, "reachable": false }),
            },
            None => json!({ "enabled": false }),
        }
    };
    *cache = Some((std::time::Instant::now(), chain.clone()));
    drop(cache);
    let invariants = st.store.check_invariants().await.map_err(ApiError::from)?;
    Ok(Json(json!({
        "database": db,
        "fedwire": fed,
        "chain": chain,
        "invariants": { "healthy": invariants.is_empty(), "violations": invariants },
        "dual_control_cents": st.controls.dual_control_cents,
        "explorer_url": st.explorer_url,
    })))
}

/// `POST /internal/demo/fed/{inbound|faults|return_outbound}`: forward a
/// scenario to the Fedwire simulator's admin endpoints.
pub async fn fed_action(
    State(st): State<AppState>,
    _: Admin,
    Path(action): Path<String>,
    body: Bytes,
) -> HttpResult<Response> {
    let Some(base) = &st.dashboard_fed_url else {
        return Err(disabled());
    };
    if !matches!(action.as_str(), "inbound" | "faults" | "return_outbound") {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "resource_missing",
            "Unknown demo action.",
            None,
        ));
    }
    let value = crate::http::json_body(&body)?;
    let r = reqwest::Client::new()
        .post(format!("{base}/fedwire/admin/{action}"))
        .json(&value)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| {
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "api_error",
                "simulator_unreachable",
                format!("The Fedwire simulator did not answer: {e}"),
                None,
            )
        })?;
    let status = StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let out: Value = r.json().await.unwrap_or(Value::Null);
    Ok((status, Json(out)).into_response())
}

/// `POST /internal/demo/chain/deposit {"client": "acct_...", "cents": 2500}`:
/// send test USDC from the demo wallet to the client's deposit address, so
/// the dashboard can show a deposit arriving. Only with the dashboard on and
/// a demo wallet configured.
pub async fn chain_deposit(
    State(st): State<AppState>,
    _: Admin,
    body: Bytes,
) -> HttpResult<Json<Value>> {
    use alloy::network::EthereumWallet;
    use alloy::primitives::{Address, U256};
    use alloy::providers::ProviderBuilder;
    use alloy::signers::local::PrivateKeySigner;
    alloy::sol! {
        #[sol(rpc)]
        interface IToken {
            function transfer(address to, uint256 amount) external returns (bool);
        }
    }
    let (Some(_), Some(funder), Some(chain)) =
        (&st.dashboard_fed_url, &st.demo_funder, &st.rails.base_vault)
    else {
        return Err(disabled());
    };
    let req = crate::http::json_body(&body)?;
    let cents = req["cents"]
        .as_i64()
        .filter(|c| (1..=100_000).contains(c))
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "parameter_invalid",
                "cents must be between 1 and 100000",
                Some("cents"),
            )
        })?;
    let client = req["client"]
        .as_str()
        .and_then(ledger_core::AccountId::parse)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "parameter_invalid",
                "client must be an acct_ ID",
                Some("client"),
            )
        })?;
    let address = st
        .store
        .deposit_address(&client)
        .await
        .map_err(ApiError::from)?;
    let to: Address = address.parse().map_err(|_| disabled())?;
    let signer: PrivateKeySigner = funder.private_key.parse().map_err(|_| disabled())?;
    let url = funder.rpc_url.parse().map_err(|_| disabled())?;
    let provider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(signer))
        .connect_http(url);
    let token = chain.token().await.map_err(|e| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "api_error",
            "chain_unavailable",
            e.to_string(),
            None,
        )
    })?;
    let units = U256::from(u64::try_from(cents).unwrap_or(0) * 10_000);
    let pending = IToken::new(token, &provider)
        .transfer(to, units)
        .send()
        .await
        .map_err(|e| {
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "api_error",
                "chain_error",
                e.to_string(),
                None,
            )
        })?;
    let tx = format!("{:#x}", pending.tx_hash());
    Ok(Json(
        json!({ "deposit_address": address, "tx_hash": tx, "units": units.to_string() }),
    ))
}

async fn rpc(url: &str, method: &str, params: Value) -> Result<Value, String> {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let r: Value = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?
        .post(url)
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    match r.get("error") {
        Some(e) => Err(e.to_string()),
        None => Ok(r["result"].clone()),
    }
}

/// The public block explorer for a chain, from its chain ID: Base Sepolia
/// and Base mainnet. Other chains (such as a local anvil) have none.
pub async fn explorer_for_chain(rpc_url: &str) -> Option<String> {
    // A rate-limited provider may refuse the first try.
    let mut id = None;
    for wait in [0u64, 1, 2, 4] {
        tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        if let Ok(v) = rpc(rpc_url, "eth_chainId", json!([])).await {
            id = Some(v);
            break;
        }
    }
    let id = id?;
    match id.as_str()? {
        "0x14a34" => Some("https://sepolia.basescan.org".into()), // 84532
        "0x2105" => Some("https://basescan.org".into()),          // 8453
        _ => None,
    }
}

fn hex_u64(v: &Value) -> Option<u64> {
    u64::from_str_radix(v.as_str()?.trim_start_matches("0x"), 16).ok()
}

/// `GET /internal/demo/chain/tx/{hash}`: a transaction as the chain node
/// reports it, with any token transfers decoded. The dashboard shows this
/// when the chain has no public block explorer (a local anvil chain).
pub async fn chain_tx(
    State(st): State<AppState>,
    _: Admin,
    axum::extract::Path(hash): axum::extract::Path<String>,
) -> HttpResult<Json<Value>> {
    let (Some(_), Some(url)) = (&st.dashboard_fed_url, &st.chain_rpc_url) else {
        return Err(disabled());
    };
    if hash.len() != 66
        || !hash.starts_with("0x")
        || !hash[2..].chars().all(|c| c.is_ascii_hexdigit())
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "parameter_invalid",
            "not a transaction hash",
            Some("hash"),
        ));
    }
    let chain_err = |e: String| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "api_error",
            "chain_unavailable",
            e,
            None,
        )
    };
    let tx = rpc(url, "eth_getTransactionByHash", json!([hash]))
        .await
        .map_err(chain_err)?;
    let receipt = rpc(url, "eth_getTransactionReceipt", json!([hash]))
        .await
        .map_err(chain_err)?;
    let head = rpc(url, "eth_blockNumber", json!([]))
        .await
        .map_err(chain_err)?;
    if tx.is_null() {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "resource_missing",
            "the chain does not know this transaction",
            None,
        ));
    }
    const TRANSFER: &str = "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef";
    let topic_addr = |t: &Value| {
        t.as_str()
            .map(|s| format!("0x{}", &s[s.len().saturating_sub(40)..]))
    };
    let transfers: Vec<Value> = receipt["logs"]
        .as_array()
        .map(|logs| {
            logs.iter()
                .filter(|l| l["topics"][0].as_str() == Some(TRANSFER))
                .map(|l| {
                    let units = l["data"]
                        .as_str()
                        .and_then(|d| {
                            alloy::primitives::U256::from_str_radix(d.trim_start_matches("0x"), 16)
                                .ok()
                        })
                        .map(|u| u.to_string());
                    json!({ "token": l["address"], "from": topic_addr(&l["topics"][1]),
                            "to": topic_addr(&l["topics"][2]), "units": units })
                })
                .collect()
        })
        .unwrap_or_default();
    let block = hex_u64(&receipt["blockNumber"]);
    let head = hex_u64(&head);
    Ok(Json(json!({
        "hash": hash,
        "from": tx["from"],
        "to": tx["to"],
        "nonce": hex_u64(&tx["nonce"]),
        "block": block,
        "confirmations": block.zip(head).map(|(b, h)| h.saturating_sub(b) + 1),
        "status": match receipt["status"].as_str() { Some("0x1") => "success", Some(_) => "reverted", None => "pending" },
        "gas_used": hex_u64(&receipt["gasUsed"]),
        "transfers": transfers,
    })))
}

/// `GET /internal/demo/chain/activity`: the bank's recent on-chain
/// transactions (USDC payouts from the vault and USDC deposits to client
/// addresses), newest first, plus who owns the vault.
pub async fn chain_activity(State(st): State<AppState>, _: Admin) -> HttpResult<Json<Value>> {
    if st.dashboard_fed_url.is_none() || st.rails.base_vault.is_none() {
        return Err(disabled());
    }
    let rows = sqlx::query(
        "SELECT * FROM (
             SELECT 'payout' AS kind, p.id, p.amount, p.status, p.rail_ref AS tx_hash,
                    c.name AS client, p.created_at
             FROM payments p JOIN clients c ON c.id = p.client_id
             WHERE p.rail = 'base_usdc' AND p.rail_ref IS NOT NULL
             UNION ALL
             SELECT 'deposit', i.id, i.amount, i.status, split_part(i.rail_message_id, ':', 1),
                    c.name, i.created_at
             FROM inbound_transfers i LEFT JOIN clients c ON c.id = i.client_id
             WHERE i.rail = 'base_usdc'
         ) t ORDER BY created_at DESC LIMIT 25",
    )
    .fetch_all(st.store.pool())
    .await
    .map_err(|e| ApiError::from(store::StoreError::from(e)))?;
    use sqlx::Row;
    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "kind": r.get::<String, _>("kind"),
                "id": r.get::<String, _>("id"),
                "amount": r.get::<i64, _>("amount"),
                "status": r.get::<String, _>("status"),
                "tx_hash": r.get::<String, _>("tx_hash"),
                "client": r.get::<Option<String>, _>("client"),
                "created": r.get::<chrono::DateTime<chrono::Utc>, _>("created_at").timestamp(),
            })
        })
        .collect();
    // Who owns the vault, and if it is a Safe, how many signatures it needs.
    let mut owner = Value::Null;
    if let (Some(url), Some(chain)) = (&st.chain_rpc_url, &st.rails.base_vault) {
        let call = |to: String, data: &str| {
            rpc(
                url,
                "eth_call",
                json!([{ "to": to, "data": data }, "latest"]),
            )
        };
        if let Ok(v) = call(chain.vault_address(), "0x8da5cb5b").await {
            if let Some(word) = v.as_str().filter(|w| w.len() == 66) {
                let addr = format!("0x{}", &word[26..]);
                let threshold = call(addr.clone(), "0xe75235b8")
                    .await
                    .ok()
                    .and_then(|t| hex_u64(&t));
                // getOwners() returns (offset, length, owners...): the owner
                // count is the length word. Only asked when it is a Safe.
                let owners = match threshold {
                    Some(_) => call(addr.clone(), "0xa0e67e2b")
                        .await
                        .ok()
                        .and_then(|o| {
                            o.as_str()
                                .filter(|s| s.len() >= 130)
                                .map(|s| s[66..130].to_owned())
                        })
                        .and_then(|w| u64::from_str_radix(&w, 16).ok()),
                    None => None,
                };
                owner =
                    json!({ "address": addr, "safe_threshold": threshold, "safe_owners": owners });
            }
        }
    }
    Ok(Json(json!({ "items": items, "vault_owner": owner })))
}
