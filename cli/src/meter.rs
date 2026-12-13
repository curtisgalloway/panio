// SPDX-FileCopyrightText: 2026 The Panio Authors
// SPDX-License-Identifier: Apache-2.0

//! The power channel's `meter_cmd` contract: the first line of the hook's
//! stdout is one JSON object `{"power_w": 1.2, "voltage_v": 123.1,
//! "current_a": 0.016}`. `power_w` is required and finite; the other two are
//! optional; unknown keys are ignored. Parsing and formatting only; running
//! the hook is `main.rs`'s job (docs/dev/power-meter-design.md).

use serde_json::{json, Map, Value};

/// One reading from a `meter_cmd`.
#[derive(Debug, Clone, PartialEq)]
pub struct MeterReading {
    pub power_w: f64,
    pub voltage_v: Option<f64>,
    pub current_a: Option<f64>,
}

/// A finite JSON number under `key`, if the key is present.
fn number(obj: &Map<String, Value>, key: &str, line: &str) -> Result<Option<f64>, String> {
    match obj.get(key) {
        None => Ok(None),
        Some(v) => match v.as_f64() {
            Some(n) if n.is_finite() => Ok(Some(n)),
            _ => Err(format!(
                "meter_cmd output: '{key}' must be a number — got: {line}"
            )),
        },
    }
}

/// Reads the first line of a meter_cmd's stdout. Err is a message for the user.
pub fn parse_meter_output(stdout: &str) -> Result<MeterReading, String> {
    let line = stdout.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        return Err(
            "meter_cmd printed nothing on stdout; expected one JSON line \
             like {\"power_w\": 1.2}"
                .to_string(),
        );
    }
    let value: Value = serde_json::from_str(line).map_err(|e| {
        format!("meter_cmd output is not JSON ({e}); expected {{\"power_w\": 1.2}} — got: {line}")
    })?;
    let Some(obj) = value.as_object() else {
        return Err(format!(
            "meter_cmd output is not a JSON object; expected {{\"power_w\": 1.2}} — got: {line}"
        ));
    };
    let Some(power_w) = number(obj, "power_w", line)? else {
        return Err(format!("meter_cmd output has no 'power_w' — got: {line}"));
    };
    Ok(MeterReading {
        power_w,
        voltage_v: number(obj, "voltage_v", line)?,
        current_a: number(obj, "current_a", line)?,
    })
}

/// A number the way the contract examples print it: at least one decimal.
fn num(n: f64) -> String {
    format!("{n:?}")
}

/// "Power 1.2 W  (123.1 V, 0.016 A)", "Power 1.2 W  (123.1 V)", or "Power 1.2 W".
pub fn human_line(r: &MeterReading) -> String {
    let mut extras = Vec::new();
    if let Some(v) = r.voltage_v {
        extras.push(format!("{} V", num(v)));
    }
    if let Some(a) = r.current_a {
        extras.push(format!("{} A", num(a)));
    }
    let mut line = format!("Power {} W", num(r.power_w));
    if !extras.is_empty() {
        line.push_str(&format!("  ({})", extras.join(", ")));
    }
    line
}

/// {"target":"pi5","power_w":1.2,"voltage_v":123.1,"current_a":0.016}, absent optionals omitted.
pub fn json_line(target: &str, r: &MeterReading) -> Value {
    let mut v = json!({ "target": target, "power_w": r.power_w });
    if let Some(volts) = r.voltage_v {
        v["voltage_v"] = json!(volts);
    }
    if let Some(amps) = r.current_a {
        v["current_a"] = json!(amps);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_and_minimal_readings() {
        assert_eq!(
            parse_meter_output("{\"power_w\": 1.2, \"voltage_v\": 123.1, \"current_a\": 0.016}\n"),
            Ok(MeterReading {
                power_w: 1.2,
                voltage_v: Some(123.1),
                current_a: Some(0.016)
            })
        );
        assert_eq!(
            parse_meter_output("{\"power_w\":0,\"energy_wh\":5}\nwarning: later line\n"),
            Ok(MeterReading {
                power_w: 0.0,
                voltage_v: None,
                current_a: None
            })
        );
    }

    #[test]
    fn refuses_output_outside_the_contract() {
        for bad in [
            "",
            "on\n",
            "{}",
            "{\"power_w\":\"1.2\"}",
            "{\"power_w\":null}",
            "[1.2]",
            "{\"power_w\":1.2,\"voltage_v\":\"x\"}",
        ] {
            assert!(parse_meter_output(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn errors_quote_the_output() {
        let e = parse_meter_output("{\"power_w\":\"1.2\"}").unwrap_err();
        assert!(e.contains("{\"power_w\":\"1.2\"}"), "{e}");
        let e = parse_meter_output("on\n").unwrap_err();
        assert!(e.contains("on"), "{e}");
    }

    #[test]
    fn formats_lines() {
        let full = MeterReading {
            power_w: 1.2,
            voltage_v: Some(123.1),
            current_a: Some(0.016),
        };
        assert_eq!(human_line(&full), "Power 1.2 W  (123.1 V, 0.016 A)");
        let bare = MeterReading {
            power_w: 12.0,
            voltage_v: None,
            current_a: None,
        };
        assert_eq!(human_line(&bare), "Power 12.0 W");
        assert_eq!(
            json_line("pi5", &bare).to_string(),
            r#"{"power_w":12.0,"target":"pi5"}"#
        );
    }
}
