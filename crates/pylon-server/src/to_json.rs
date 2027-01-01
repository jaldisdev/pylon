//
// This source file is part of the Pylon open source project.
//
// Copyright (c) 2026-present Jaldis B.V.
//
// Licensed under the MIT OR Apache-2.0 license (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://opensource.org/licenses/MIT
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//

//! Converts `pylon_client::Value` into `serde_json::Value` for the JSON
//! API responses — the counterpart of
//! `_to_jsonable`. Considerably simpler than the Python original: `Value`
//! is already a generic, fully-decoded tree (no dataclass hydration, no
//! `__pylon_saved__`-style internal bookkeeping keys to filter out), so
//! this is a straight structural map.
//!
//! A few leaf conversions are deliberate new choices rather than a
//! byte-for-byte port, noted inline where that's the case.

use chrono::{Duration as ChronoDuration, NaiveDate, NaiveTime};
use pylon_client::{Group, Object, Range, Value};
use serde_json::{Map, Value as Json};

const PG_EPOCH_YEAR: i32 = 2000;

fn pg_epoch_date() -> NaiveDate {
    NaiveDate::from_ymd_opt(PG_EPOCH_YEAR, 1, 1).expect("2000-01-01 is always valid")
}

fn date_to_iso(days: i32) -> String {
    (pg_epoch_date() + ChronoDuration::days(i64::from(days)))
        .format("%Y-%m-%d")
        .to_string()
}

fn time_to_iso(microseconds: i64) -> String {
    let secs = microseconds.div_euclid(1_000_000);
    let micros = microseconds.rem_euclid(1_000_000);
    let time = NaiveTime::from_num_seconds_from_midnight_opt(secs as u32, (micros * 1000) as u32)
        .unwrap_or_else(|| NaiveTime::from_hms_opt(0, 0, 0).unwrap());
    time.format("%H:%M:%S%.6f").to_string()
}

fn timestamp_to_iso(microseconds: i64) -> String {
    let naive = pg_epoch_date().and_hms_opt(0, 0, 0).unwrap() + ChronoDuration::microseconds(microseconds);
    naive.format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
}

fn timestamptz_to_iso(microseconds: i64) -> String {
    format!("{}+00:00", timestamp_to_iso(microseconds))
}

/// `Duration` (Postgres `interval`) has no dedicated case in the Python
/// original either (it isn't one of the `isinstance` checks in
/// `_to_jsonable`) — this ISO-8601 duration string is a deliberate new
/// choice, not a port of existing behavior.
fn duration_to_iso(months: i32, days: i32, microseconds: i64) -> String {
    let secs = microseconds.div_euclid(1_000_000);
    let micros = microseconds.rem_euclid(1_000_000);
    if micros == 0 {
        format!("P{months}M{days}DT{secs}S")
    } else {
        format!("P{months}M{days}DT{secs}.{micros:06}S")
    }
}

fn object_to_json(obj: &Object) -> Json {
    let mut map = Map::new();
    // `__pylon_type__` passes through as its own key when present — mirrors
    // `_to_jsonable`'s explicit exception for that one dunder-prefixed
    // attribute (every other `__pylon_*` key it strips is Python-only
    // bookkeeping `Object` never carries in the first place).
    if let Some(type_name) = obj.type_name() {
        map.insert("__pylon_type__".to_string(), Json::from(type_name));
    }
    for (name, value) in obj.fields() {
        map.insert(name.to_string(), value_to_json(value));
    }
    Json::Object(map)
}

fn range_to_json(range: &Range) -> Json {
    serde_json::json!({
        "lower": range.lower.as_ref().map(value_to_json),
        "upper": range.upper.as_ref().map(value_to_json),
        "inc_lower": range.inc_lower,
        "inc_upper": range.inc_upper,
        "empty": range.empty,
    })
}

fn group_to_json(group: &Group) -> Json {
    serde_json::json!({
        "key": object_to_json(&group.key),
        "grouping": group.grouping,
        "elements": group.elements.iter().map(value_to_json).collect::<Vec<_>>(),
    })
}

pub fn value_to_json(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Int64(i) => Json::from(*i),
        Value::Float64(f) => Json::from(*f),
        Value::Str(s) => Json::from(s.clone()),
        // No dedicated `bytes` case in `_to_jsonable` either (it would hit
        // the catch-all `return value`, which isn't actually JSON-safe for
        // raw Python `bytes`) — hex-encoding is a deliberate, safe new
        // choice rather than replicating that latent gap.
        Value::Bytes(b) => Json::from(hex::encode(b)),
        Value::Uuid(u) => Json::from(u.to_string()),
        // Every digit, as its own text. A `numeric` is arbitrary precision
        // and JSON's number is not — and neither is the browser's, which
        // parses one into a float64 whatever the wire said, so a number
        // here loses the value twice over: `12.3400` arrives as `12.34`
        // (the scale a money column is written in) and a 70-digit value as
        // the nearest float. `ScalarValue` renders a string at a
        // `{"kind": "decimal"}`-tagged position exactly as it reads it (the
        // same branch a pending Data Explorer edit already takes), and
        // `value_shape::merge_decimal_tags` is what guarantees the
        // position carries that tag.
        Value::Decimal(s) => Json::from(s.clone()),
        Value::Duration {
            months,
            days,
            microseconds,
        } => Json::from(duration_to_iso(*months, *days, *microseconds)),
        Value::Date(days) => Json::from(date_to_iso(*days)),
        Value::Time(us) => Json::from(time_to_iso(*us)),
        Value::Timestamp(us) => Json::from(timestamp_to_iso(*us)),
        Value::Timestamptz(us) => Json::from(timestamptz_to_iso(*us)),
        Value::Range(r) => range_to_json(r),
        Value::Array(items) => Json::Array(items.iter().map(value_to_json).collect()),
        Value::Tuple(items) => Json::Array(items.iter().map(value_to_json).collect()),
        Value::Object(obj) => object_to_json(obj),
        // The enum's own string label — matches what the frontend actually
        // needs to display/compare, not an internally-tagged representation.
        Value::Enum { value, .. } => Json::from(value.clone()),
        Value::Group(g) => group_to_json(g),
        Value::VectorSearch { object, distance } => {
            serde_json::json!({"object": value_to_json(object), "distance": distance})
        }
        Value::FtsSearch { object, score } => {
            serde_json::json!({"object": value_to_json(object), "score": score})
        }
    }
}

/// Structured error payload for a PyQL compile failure — the Rust
/// counterpart of `_pylon_error_payload`. `hint`/`details` are omitted
/// entirely: confirmed this session that `pylon-py`'s own
/// `construct_pylon_error` never actually populates them (only
/// `query`/`position_start`/`position_end`/`line`/`col` are passed to
/// `PylonError._from_transpiler`), so those fields are dead code in the
/// current system, not something this port needs to replicate.
pub fn compile_error_payload(err: &pylon_core::error::PyQLError) -> Json {
    let (class_name, message, position) = err.class_name_message_position();
    let mut payload = serde_json::json!({"error": message, "errorType": class_name});
    // `Position { line: 0, col: 0 }` is this codebase's own established
    // "no meaningful position" sentinel (used throughout `ir/compiler.rs`
    // for errors with nothing to point at).
    if position.line != 0 || position.col != 0 {
        payload["position"] = serde_json::json!({"line": position.line, "col": position.col});
    }
    payload
}

/// Error payload for anything else (`pylon_client::Error`) — no compile
/// position to report, just a message and a coarse error-kind label.
pub fn client_error_payload(err: &pylon_client::Error) -> Json {
    match err {
        pylon_client::Error::Compile(e) => compile_error_payload(e),
        // `tokio_postgres::Error`'s own `Display` collapses every real
        // server-side failure to the generic string `"db error"` — the
        // actual detail (e.g. a unique-constraint violation's message)
        // lives one level deeper, in `pg_message()`. Discovered live while
        // testing this endpoint against a real Postgres, not a Python-
        // parity concern (Python surfaces the equivalent detail via
        // the driver's own typed exceptions).
        pylon_client::Error::Db(e) => {
            serde_json::json!({"error": e.pg_message(), "errorType": "PylonExecutionError"})
        }
        _ => serde_json::json!({"error": err.to_string(), "errorType": "PylonExecutionError"}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_decimal_keeps_every_digit_it_was_written_with() {
        // Both halves of what a float64 would have cost: the scale a money
        // column is written in, and a value no float can hold.
        assert_eq!(
            value_to_json(&Value::Decimal("12.3400".to_string())),
            Json::from("12.3400")
        );
        let exact = "0.00000039999999999999998189924473035450347424557548947632312774658203125";
        assert_eq!(value_to_json(&Value::Decimal(exact.to_string())), Json::from(exact));
    }

    #[test]
    fn a_non_finite_decimal_travels_as_itself_too() {
        // Postgres renders `NaN` for numeric; JSON has no literal for it,
        // and a float64 conversion used to make it `null`.
        assert_eq!(value_to_json(&Value::Decimal("NaN".to_string())), Json::from("NaN"));
    }

    #[test]
    fn a_float_is_still_a_json_number() {
        assert_eq!(value_to_json(&Value::Float64(1.5)), Json::from(1.5));
    }
}
