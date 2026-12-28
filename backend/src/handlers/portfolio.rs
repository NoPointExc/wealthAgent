//! Portfolio allocation feed: each position's share of the portfolio, for
//! low-frequency consumers such as a bedside screen saver that poll daily.
//!
//! GET /api/v1/portfolio/allocation[?include_cash=false]
//!
//! Auth: a bearer token with the narrow `portfolio` scope (minted from the
//! Connect page's "Screen Saver" entry) or the general `read` scope.
//! A `portfolio`-only token sees **percentages only**: dollar amounts
//! (`total_cents`, `value_cents`) are added just for `read` callers. A token
//! sitting on a display device therefore can't reveal balances or transactions.
//!
//! Responses carry a weak ETag and `Cache-Control: private, max-age=3600`;
//! send `If-None-Match` to get a bodiless 304 when nothing changed.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};

use crate::models::SuccessResponse;
use crate::{auth::AuthUser, db, error::AppError, privacy, AppState};

pub const PORTFOLIO_SCOPE: &str = "portfolio";

#[derive(Debug, Deserialize, Default)]
pub struct AllocationQuery {
    /// Count cash in the whole (as one `CASH` position). Default true.
    pub include_cash: Option<bool>,
}

#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PositionKind {
    Security,
    Cash,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct AllocationPosition {
    /// Upper-cased ticker, `CASH` for the merged cash line, or "" when the
    /// holding has no ticker (e.g. a target-date trust) — match on `name` then.
    pub symbol: String,
    pub name: String,
    pub kind: PositionKind,
    /// Share of the whole, 0–100, rounded to 2 decimals.
    pub weight_pct: f64,
    /// Only for callers with the `read` scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_cents: Option<i64>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct AllocationData {
    /// Date of the newest balance snapshot behind these numbers (YYYY-MM-DD).
    pub as_of: Option<String>,
    pub generated_at: String,
    /// Only for callers with the `read` scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_cents: Option<i64>,
    /// Largest first.
    pub positions: Vec<AllocationPosition>,
}

/// One holdings row as the allocation math needs it.
#[derive(Debug, Clone)]
pub struct AllocRow {
    pub symbol: String,
    pub name: String,
    pub value_cents: i64,
}

/// Cash-like rows: the synthetic CASH line, currency balances (`CUR:USD`)
/// and brokerage sweep funds. They merge into a single `CASH` position.
fn is_cash_like(symbol: &str, name: &str) -> bool {
    symbol.eq_ignore_ascii_case("CASH")
        || symbol.to_ascii_uppercase().starts_with("CUR:")
        || name.to_ascii_lowercase().contains("deposit sweep")
}

/// Group rows (by ticker, or by name when there is none), merge cash, drop
/// debt and non-positive values, and compute weights. Values stay exact cents
/// here; the handler decides whether to expose them.
pub fn compute_allocation(rows: &[AllocRow], include_cash: bool) -> (i64, Vec<AllocationPosition>) {
    let mut by_key: HashMap<String, AllocationPosition> = HashMap::new();
    for r in rows {
        let sym = r.symbol.trim();
        let name = r.name.trim();
        if sym.eq_ignore_ascii_case("DEBT") || r.value_cents <= 0 {
            continue;
        }
        let cash = is_cash_like(sym, name);
        if cash && !include_cash {
            continue;
        }
        let (key, symbol, kind, label) = if cash {
            ("CASH".to_string(), "CASH".to_string(), PositionKind::Cash, "Cash".to_string())
        } else if !privacy::is_sentinel_symbol(sym) {
            (format!("s:{}", sym.to_uppercase()), sym.to_uppercase(), PositionKind::Security, name.to_string())
        } else {
            (format!("n:{name}"), String::new(), PositionKind::Security, name.to_string())
        };
        let entry = by_key.entry(key).or_insert_with(|| AllocationPosition {
            symbol,
            name: label,
            kind,
            weight_pct: 0.0,
            value_cents: Some(0),
        });
        *entry.value_cents.get_or_insert(0) += r.value_cents;
    }
    let total: i64 = by_key.values().filter_map(|p| p.value_cents).sum();
    let mut positions: Vec<AllocationPosition> = by_key.into_values().collect();
    for p in &mut positions {
        let v = p.value_cents.unwrap_or(0);
        p.weight_pct = if total > 0 { (v as f64 * 10000.0 / total as f64).round() / 100.0 } else { 0.0 };
    }
    positions.sort_by(|a, b| {
        b.value_cents.cmp(&a.value_cents).then_with(|| a.symbol.cmp(&b.symbol)).then_with(|| a.name.cmp(&b.name))
    });
    (total, positions)
}

/// Strip dollar amounts for percentage-only callers.
pub fn redact_values(positions: &mut [AllocationPosition]) {
    for p in positions {
        p.value_cents = None;
    }
}

/// GET /api/v1/portfolio/allocation
pub async fn get_portfolio_allocation(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    headers: HeaderMap,
    Query(q): Query<AllocationQuery>,
) -> Result<Response, AppError> {
    let full = auth.has_scope("read");
    if !(full || auth.has_scope(PORTFOLIO_SCOPE)) {
        return Err(AppError::Forbidden("This token needs the 'portfolio' or 'read' scope.".to_string()));
    }
    let crypto = privacy::user_crypto(&state, &auth).await?;
    let mut holdings = db::list_user_asset_holdings(&state.pool, &auth.user_id).await?;
    privacy::reveal_all(&mut holdings, &crypto);

    let rows: Vec<AllocRow> = holdings
        .into_iter()
        .map(|h| AllocRow { symbol: h.symbol, name: h.name, value_cents: h.asset_value })
        .collect();
    let (total, mut positions) = compute_allocation(&rows, q.include_cash.unwrap_or(true));
    if !full {
        redact_values(&mut positions);
    }
    let as_of = db::latest_snapshot_date(&state.pool, &auth.user_id)
        .await?
        .map(|d| d.format("%Y-%m-%d").to_string());
    let data = AllocationData {
        as_of,
        generated_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        total_cents: full.then_some(total),
        positions,
    };

    // ETag over everything except generated_at.
    let etag = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        data.as_of.hash(&mut h);
        data.total_cents.hash(&mut h);
        for p in &data.positions {
            (&p.symbol, &p.name, p.weight_pct.to_bits(), p.value_cents).hash(&mut h);
        }
        format!("W/\"{:016x}\"", h.finish())
    };
    let etag_val = HeaderValue::from_str(&etag).map_err(|e| AppError::InternalServerError(e.to_string()))?;
    let cache = HeaderValue::from_static("private, max-age=3600");

    let not_modified = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == etag));
    if not_modified {
        return Ok((StatusCode::NOT_MODIFIED, [(header::ETAG, etag_val), (header::CACHE_CONTROL, cache)]).into_response());
    }
    let body = SuccessResponse { status: "success".to_string(), data };
    Ok(([(header::ETAG, etag_val), (header::CACHE_CONTROL, cache)], Json(body)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(s: &str, n: &str, v: i64) -> AllocRow {
        AllocRow { symbol: s.into(), name: n.into(), value_cents: v }
    }

    #[test]
    fn groups_weights_and_sorts() {
        let rows = vec![
            row("aapl", "Apple", 30_000),
            row("AAPL", "Apple Inc", 20_000),
            row("VTI", "Vanguard", 25_000),
            row("CASH", "Cash", 25_000),
            row("DEBT", "Margin", 99_000),
            row("TSLA", "Tesla", -5_000),
        ];
        let (total, p) = compute_allocation(&rows, true);
        assert_eq!(total, 100_000);
        assert_eq!(p[0].symbol, "AAPL");
        assert_eq!(p[0].value_cents, Some(50_000));
        assert_eq!(p[0].weight_pct, 50.0);
        assert_eq!(p.len(), 3);
        assert!(p.iter().all(|x| x.symbol != "DEBT" && x.symbol != "TSLA"));
    }

    #[test]
    fn merges_cash_like_rows() {
        let rows = vec![
            row("CASH", "Cash Balance", 1_000),
            row("CUR:USD", "U S Dollar", 1_000),
            row("QACDS", "Chase Deposit Sweep Jpmorgan Chase Bank Na", 2_000),
            row("SPY", "SPDR S&P 500", 4_000),
        ];
        let (_, p) = compute_allocation(&rows, true);
        assert_eq!(p.len(), 2);
        let cash = p.iter().find(|x| x.kind == PositionKind::Cash).unwrap();
        assert_eq!((cash.symbol.as_str(), cash.weight_pct), ("CASH", 50.0));
        let (total, p) = compute_allocation(&rows, false);
        assert_eq!((total, p.len(), p[0].weight_pct), (4_000, 1, 100.0));
    }

    #[test]
    fn unsymboled_group_by_name_and_round() {
        let rows = vec![
            row("N/A", "Target 2050 Fund", 10_000),
            row("", "Target 2050 Fund", 10_000),
            row("VOO", "S&P 500", 10_000),
        ];
        let (_, p) = compute_allocation(&rows, true);
        assert_eq!((p[0].symbol.as_str(), p[0].name.as_str()), ("", "Target 2050 Fund"));
        assert_eq!(p[0].weight_pct, 66.67);
        assert_eq!(p[1].weight_pct, 33.33);
    }

    #[test]
    fn redaction_hides_dollars_in_json() {
        let (_, mut p) = compute_allocation(&[row("SPY", "S&P", 100)], true);
        redact_values(&mut p);
        let json = serde_json::to_string(&p).unwrap();
        assert!(!json.contains("value_cents"), "{json}");
        assert!(json.contains("\"kind\":\"security\""));
    }

    #[test]
    fn empty_is_zero() {
        let (total, p) = compute_allocation(&[], true);
        assert_eq!(total, 0);
        assert!(p.is_empty());
    }
}
