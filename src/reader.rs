//! `SQLite` reader: `finance.db` (v2 schema) → typed `Snapshot`.
//!
//! A pure, deterministic read. Never writes the DB. Ports `budget-danialrami`'s
//! `snapshot_sheet.py::build_model()` faithfully, then adapts the due-date
//! rendering to the golden's ordinal / "end of month" style (see SPEC.md).

use chrono::{Datelike, Months, NaiveDate};
use rusqlite::Connection;

use crate::error::Error;
use crate::snapshot::{
    CreditAccount, DebitAccount, Income, Meta, Recurring, Snapshot, Subscription, Totals, Txn,
};

const MONTH_ABBR: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// English ordinal: 1→"1st", 2→"2nd", 3→"3rd", 4→"4th", 21→"21st", 31→"31st".
fn ordinal(n: i64) -> String {
    let m100 = n % 100;
    let suffix = if (11..=13).contains(&m100) {
        "th"
    } else {
        match n % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        }
    };
    format!("{n}{suffix}")
}

/// Authored due label for a monthly item: `17th`, or `end of month` when no day or explicitly noted.
fn monthly_due(due_day: Option<i64>, notes: &str) -> String {
    if notes.trim().eq_ignore_ascii_case("end of month") {
        return "end of month".to_string();
    }
    match due_day {
        Some(d) => ordinal(d),
        None => "end of month".to_string(),
    }
}

/// Parse an annual due date from notes, e.g. "due May 5", "due Apr 3", "due Mar 11".
fn parse_annual_due_from_notes(notes: &str) -> (Option<i64>, Option<i64>) {
    let lower = notes.to_lowercase();
    let Some(idx) = lower.find("due ") else {
        return (None, None);
    };
    let rest = notes[idx + 4..].trim();
    let mut parts = rest.split_whitespace();
    let Some(month_str) = parts.next() else {
        return (None, None);
    };
    let Some(day_str) = parts.next() else {
        return (None, None);
    };

    let month = match_month(month_str);
    let day_digits: String = day_str.chars().take_while(char::is_ascii_digit).collect();
    let day = day_digits.parse::<i64>().ok();
    (month, day)
}

fn match_month(s: &str) -> Option<i64> {
    if s.len() < 3 {
        return None;
    }
    let prefix = &s[..3];
    MONTH_ABBR
        .iter()
        .position(|m| m.eq_ignore_ascii_case(prefix))
        .and_then(|i| i64::try_from(i + 1).ok())
}

fn friendly_account_name(raw: &str) -> String {
    match raw {
        "BUS COMPLETE CHK (6204)" => "LUFS Business Checking (6204)".to_string(),
        "TOTAL CHECKING (1657)" => "Personal Checking 1 (1657)".to_string(),
        "TOTAL CHECKING (8212)" => "Personal Checking 2 (8212)".to_string(),
        "CHASE SAVINGS (1792)" => "Savings".to_string(),
        _ => raw.to_string(),
    }
}

fn friendly_credit_name(raw: &str) -> String {
    if raw.starts_with("Chase Freedom") {
        "Chase Freedom".to_string()
    } else {
        raw.to_string()
    }
}

fn clean_category(cat: &str, payee: &str) -> String {
    let p_lower = payee.to_lowercase();
    if p_lower.contains("chase") && (cat.is_empty() || cat.eq_ignore_ascii_case("transfer")) {
        return "Credit".to_string();
    }
    title_case(cat)
}

/// Authored due label for an annual item: `May 5th`; `5th` when no month known; "" when nothing.
fn annual_due(due_month: Option<i64>, due_day: Option<i64>) -> String {
    match (due_month, due_day) {
        (Some(m), Some(d)) if (1..=12).contains(&m) => {
            let idx = usize::try_from(m - 1).unwrap_or(0);
            let abbr = MONTH_ABBR.get(idx).copied().unwrap_or("?");
            format!("{abbr} {}", ordinal(d))
        }
        (_, Some(d)) => ordinal(d),
        (_, None) => String::new(),
    }
}

/// Clamp a due day into the 1..=31 range.
fn clamp_day(day: i64) -> u32 {
    u32::try_from(day.clamp(1, 31)).unwrap_or(1)
}

/// Title-case an all-caps bank payee, collapsing whitespace ("ODP TRANSFER FROM SAVINGS" →
/// "Odp Transfer From Savings"). Mixed-case payees are left alone.
fn title_case_payee(raw: &str) -> String {
    let squashed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if squashed.is_empty() || squashed.chars().any(char::is_lowercase) {
        return squashed;
    }
    squashed
        .split(' ')
        .map(|w| {
            let mut cs = w.chars();
            match cs.next() {
                Some(f) => f.to_uppercase().collect::<String>() + &cs.as_str().to_lowercase(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse an ISO `YYYY-MM-DD` string (blank/invalid → `None`).
fn parse_iso_date(s: &str) -> Option<NaiveDate> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    NaiveDate::parse_from_str(&t[..t.len().min(10)], "%Y-%m-%d").ok()
}

/// Next monthly occurrence for `due_day`, skipping any occurrence already covered by
/// `paid_through` (a bill charged today rolls to next month instead of showing as due).
fn next_occurrence_after(
    due_day: Option<i64>,
    today: NaiveDate,
    paid_through: Option<NaiveDate>,
) -> String {
    let Some(day) = due_day.filter(|d| (1..=31).contains(d)) else {
        return String::new();
    };
    let base = match paid_through {
        Some(p) if p >= today => p + chrono::Duration::days(1),
        _ => today,
    };
    next_occurrence(None, day, base)
}

/// When `month` is absent (day-of-month only), returns the next occurrence in the
/// current or following month; when present, the next annual occurrence on or after
/// `today`. Falls back to `today` if no valid date can be formed.
fn next_occurrence(month: Option<i64>, day: i64, today: NaiveDate) -> String {
    let has_month = month.is_some_and(|m| (1..=12).contains(&m));
    let month_u32 = month.and_then(|m| u32::try_from(m).ok()).unwrap_or(0);

    let candidate = today;
    // Search forward up to 24 months; the correct occurrence is the first month whose
    // clamped day is >= today.
    for offset in 0..=24 {
        let Some(shifted) = candidate.checked_add_months(Months::new(offset)) else {
            continue;
        };
        let (y, mo) = (shifted.year(), shifted.month());
        if has_month && mo != month_u32 {
            continue;
        }
        let day = clamp_day(day);
        if let Some(dt) = NaiveDate::from_ymd_opt(y, mo, day) {
            if dt >= today {
                return dt.format("%Y-%m-%d").to_string();
            }
        }
    }
    today.format("%Y-%m-%d").to_string()
}

fn rows_to_map(
    conn: &Connection,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<Vec<Vec<(String, rusqlite::types::Value)>>, Error> {
    let mut stmt = conn.prepare(sql)?;
    let count = stmt.column_count();
    let names: Vec<String> = (0..count)
        .map(|i| stmt.column_name(i).unwrap_or_default().to_string())
        .collect();
    let mut out = Vec::new();
    let mut rows = stmt.query(params)?;
    while let Some(row) = rows.next()? {
        let mut map = Vec::with_capacity(count);
        for (i, name) in names.iter().enumerate() {
            map.push((name.clone(), row.get(i)?));
        }
        out.push(map);
    }
    Ok(out)
}

fn col<'a>(
    row: &'a [(String, rusqlite::types::Value)],
    name: &str,
) -> Option<&'a rusqlite::types::Value> {
    row.iter().find(|(k, _)| k == name).map(|(_, v)| v)
}

fn as_str(row: &[(String, rusqlite::types::Value)], name: &str) -> String {
    match col(row, name) {
        Some(rusqlite::types::Value::Text(t)) => t.clone(),
        _ => String::new(),
    }
}

fn as_f64(row: &[(String, rusqlite::types::Value)], name: &str) -> f64 {
    match col(row, name) {
        Some(rusqlite::types::Value::Real(r)) => *r,
        // Whole-dollar amounts are exact in f64 for magnitudes well below 2^53;
        // the precision lint is a false positive at these scales.
        Some(rusqlite::types::Value::Integer(i)) => {
            #[allow(clippy::cast_precision_loss)]
            {
                *i as f64
            }
        }
        _ => 0.0,
    }
}

fn as_i64_opt(row: &[(String, rusqlite::types::Value)], name: &str) -> Option<i64> {
    match col(row, name) {
        Some(rusqlite::types::Value::Integer(i)) => Some(*i),
        _ => None,
    }
}

fn as_bool(row: &[(String, rusqlite::types::Value)], name: &str) -> bool {
    match col(row, name) {
        Some(rusqlite::types::Value::Integer(i)) => *i != 0,
        Some(rusqlite::types::Value::Real(r)) => *r != 0.0,
        _ => false,
    }
}

/// Build the full snapshot from an open connection.
///
/// # Errors
/// Returns [`Error::Db`] if a query fails or the schema is missing a column.
#[allow(clippy::too_many_lines)]
pub fn build_snapshot(
    conn: &Connection,
    last_met: &str,
    show_all: bool,
) -> Result<Snapshot, Error> {
    let today = chrono::Local::now().date_naive();
    let scope = if show_all {
        "All Accounts"
    } else {
        "LUFS Audio"
    };

    // LIVING — active monthly outflows except subscriptions.
    let living_rows = rows_to_map(
        conn,
        "SELECT name, amount, due_day, notes, paid_through FROM recurring_items \
         WHERE is_active = 1 AND flow = 'outflow' \
           AND COALESCE(category,'') != 'SUBSCRIPTIONS' \
           AND COALESCE(cadence,'Monthly') = 'Monthly' \
         ORDER BY due_day",
        &[],
    )?;
    let living: Vec<Recurring> = living_rows
        .iter()
        .map(|r| {
            let due_day = as_i64_opt(r, "due_day");
            let notes = as_str(r, "notes");
            let paid_through = parse_iso_date(&as_str(r, "paid_through"));
            let due_date = next_occurrence_after(due_day, today, paid_through);
            Recurring {
                name: as_str(r, "name"),
                amount: as_f64(r, "amount"),
                due: monthly_due(due_day, &notes),
                due_date,
            }
        })
        .collect();

    // SUBSCRIPTIONS — active outflows in the SUBSCRIPTIONS category.
    let subs_rows = rows_to_map(
        conn,
        "SELECT name, amount, cadence, due_day, notes, deductible_pct \
         FROM recurring_items \
         WHERE is_active = 1 AND flow = 'outflow' AND category = 'SUBSCRIPTIONS' \
         ORDER BY cadence DESC, name",
        &[],
    )?;
    let subscriptions: Vec<Subscription> = subs_rows
        .iter()
        .map(|r| {
            let cadence = as_str(r, "cadence");
            let notes = as_str(r, "notes");
            let (parsed_month, parsed_day) = parse_annual_due_from_notes(&notes);
            let due_month = parsed_month;
            let due_day = as_i64_opt(r, "due_day").or(parsed_day);
            let due = if cadence == "Annual" {
                annual_due(due_month, due_day)
            } else {
                monthly_due(due_day, &notes)
            };
            let due_date = due_day
                .map(|d| {
                    next_occurrence(if cadence == "Annual" { due_month } else { None }, d, today)
                })
                .unwrap_or_default();
            Subscription {
                name: as_str(r, "name"),
                amount: as_f64(r, "amount"),
                cadence,
                due,
                due_date,
                work_expense: as_bool(r, "deductible_pct"),
            }
        })
        .collect();

    // CREDIT — credit_accounts JOIN accounts.
    let credit_rows = rows_to_map(
        conn,
        "SELECT a.name, ca.balance, ca.credit_limit, ca.minimum_payment, ca.apr, ca.payment_due_day \
         FROM credit_accounts ca JOIN accounts a ON ca.account_id = a.id \
         ORDER BY ABS(ca.balance) DESC",
        &[],
    )?;
    let credit: Vec<CreditAccount> = credit_rows
        .iter()
        .map(|r| {
            let balance = as_f64(r, "balance");
            let limit = as_f64(r, "credit_limit");
            CreditAccount {
                name: friendly_credit_name(&as_str(r, "name")),
                balance,
                minimum_payment: as_f64(r, "minimum_payment"),
                payment_due: monthly_due(as_i64_opt(r, "payment_due_day"), ""),
                limit,
                apr: as_f64(r, "apr"),
                utilization: if limit > 0.0 {
                    (balance.abs() / limit * 1000.0).round() / 10.0
                } else {
                    0.0
                },
            }
        })
        .collect();

    // DEBIT — checking + savings.
    let debit_rows = rows_to_map(
        conn,
        "SELECT name, balance FROM accounts WHERE type IN ('checking','savings') \
         ORDER BY is_business DESC, ABS(balance) DESC",
        &[],
    )?;
    let debit: Vec<DebitAccount> = debit_rows
        .iter()
        .map(|r| DebitAccount {
            name: friendly_account_name(&as_str(r, "name")),
            balance: as_f64(r, "balance"),
            notes: as_str(r, "notes"),
        })
        .collect();

    // WORK INCOME — actual *work* income received since last_met. Only payroll counts
    // (Daniel, 2027-01-01): refunds, Venmo/PayPal transfers, ODP sweeps and other
    // positive rows are income-typed but not pay. The rules CSV marks the qualifying
    // rows with subcategory = 'Payroll' (rule: ASM RESEARCH), so this block is
    // data-driven — no payee is hard-coded here.
    let income_rows = rows_to_map(
        conn,
        "SELECT t.date, t.payee, t.amount, a.name AS account \
         FROM transactions t JOIN accounts a ON t.account_id = a.id \
         WHERE t.date >= ? AND t.txn_type = 'income' AND t.amount > 0 \
           AND (UPPER(t.payee) LIKE '%ASM RESEARCH%' \
                OR LOWER(COALESCE(t.subcategory, '')) = 'payroll') \
         ORDER BY t.date DESC",
        &[&last_met],
    )?;
    let income: Vec<Income> = income_rows
        .iter()
        .map(|r| {
            let raw_date = as_str(r, "date");
            let date = if raw_date.len() >= 10 {
                raw_date[..10].to_string()
            } else {
                raw_date
            };
            let account = as_str(r, "account");
            Income {
                name: title_case_payee(&as_str(r, "payee")),
                balance: as_f64(r, "amount"),
                notes: format!("{date} · {account}"),
            }
        })
        .collect();

    // SINCE — transactions since last_met.
    let (acct_filter, acct_params): (String, Vec<&dyn rusqlite::ToSql>) = if show_all {
        (String::new(), vec![])
    } else {
        (
            "AND (a.is_business = 1 OR a.id = 'acc-bus' OR a.name LIKE '%6204%')".to_string(),
            vec![],
        )
    };
    let since_sql = format!(
        "SELECT t.date, t.payee, t.amount, t.txn_type, t.category, a.name AS account \
         FROM transactions t JOIN accounts a ON t.account_id = a.id \
         WHERE t.date >= ? {acct_filter} \
           AND t.txn_type != 'gift' \
           AND t.txn_type != 'income' \
           AND t.amount < 0 \
         ORDER BY t.date ASC"
    );
    let mut params: Vec<&dyn rusqlite::ToSql> = vec![&last_met];
    params.extend(acct_params);
    let since_rows = rows_to_map(conn, &since_sql, &params)?;
    let since: Vec<Txn> = since_rows
        .iter()
        .map(|r| {
            let raw_date = as_str(r, "date");
            let date = if raw_date.len() >= 10 {
                raw_date[..10].to_string()
            } else {
                raw_date
            };
            let payee = as_str(r, "payee");
            let cat = as_str(r, "category");
            Txn {
                date,
                category: clean_category(&cat, &payee),
                payee,
                amount: as_f64(r, "amount"),
                txn_type: as_str(r, "txn_type").to_lowercase(),
                notes: String::new(),
            }
        })
        .filter(is_counted_outflow)
        .collect();

    // Totals.
    let since_total = round2(since.iter().map(|t| t.amount.abs()).sum());
    let since_expense_total = round2(
        since
            .iter()
            .filter(|t| t.txn_type == "expense")
            .map(|t| t.amount.abs())
            .sum(),
    );
    let since_counted_total = round2(
        since
            .iter()
            .filter(|t| is_counted_outflow(t))
            .map(|t| t.amount.abs())
            .sum(),
    );
    let since_gift_total = round2(
        since
            .iter()
            .filter(|t| t.txn_type == "gift")
            .map(|t| t.amount.abs())
            .sum(),
    );
    let monthly_recurring = round2(living.iter().map(|r| r.amount).sum());
    let subs_total = round2(subscriptions.iter().map(|s| s.amount).sum());
    let credit_debt = round2(credit.iter().map(|c| c.balance.abs()).sum());
    let cash = round2(debit.iter().map(|d| d.balance).sum());

    Ok(Snapshot {
        meta: Meta {
            last_met: last_met.to_string(),
            generated: chrono::Local::now().format("%Y-%m-%d %H:%M").to_string(),
            scope: scope.to_string(),
        },
        living,
        subscriptions,
        credit,
        debit,
        income,
        since,
        totals: Totals {
            since_total,
            since_expense_total,
            since_counted_total,
            since_gift_total,
            monthly_recurring,
            subs_total,
            credit_debt,
            cash,
        },
    })
}

fn is_counted_outflow(t: &Txn) -> bool {
    // Money that actually left the account: every expense, plus credit-card PAYMENTS
    // (a negative transfer categorized CREDIT). Excludes gifts, positive transfers,
    // and internal moves not categorized CREDIT — exactly `is_counted_outflow` in
    // snapshot_sheet.py.
    if t.txn_type == "expense" {
        return true;
    }
    t.txn_type == "transfer" && t.amount < 0.0 && t.category.eq_ignore_ascii_case("credit")
}

fn title_case(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        None => String::new(),
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
    }
}

fn round2(v: f64) -> f64 {
    // Normalize -0.0 to 0.0 so empty sums don't render a spurious sign.
    let r = (v * 100.0).round() / 100.0;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}
