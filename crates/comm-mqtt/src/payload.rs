//! Payload 编解码（JSON，单行）。
//!
//! 上行（`<prefix>/points/<id>`）：
//!
//! ```json
//! {"value":1.5,"type":"double","quality":"good","ts_ms":1763500000000,"revision":42}
//! ```
//!
//! `type` 是自描述字段：JSON 数字本身分不清 i32/i64/f64，外部系统（Node-RED、
//! 组态软件）靠它决定怎么解释 `value`。
//!
//! 下行（`<prefix>/set/<id>`）只需要 `value`：
//!
//! ```json
//! {"value":1.5}
//! ```
//!
//! 也接受裸文本（`1.5`、`true`、`hello`）——手写工具和 `mosquitto_pub` 不用拼 JSON。
//! 目标类型以 `PointStore` 里的当前值为准，不信任 payload 里的 `type`：
//! 让外部系统声明类型会导致「写错类型却覆盖成功」，宁可报类型不匹配。

use anyhow::{Context, Result, bail};
use comm_core::{
    PointQuality, PointState, PointValue, StructureField, StructureFieldValue, StructureValue,
};
use serde_json::{Map, Value};
use std::time::{SystemTime, UNIX_EPOCH};

fn type_name(value: &PointValue) -> &'static str {
    match value {
        PointValue::Boolean(_) => "boolean",
        PointValue::Int32(_) => "int32",
        PointValue::Int64(_) => "int64",
        PointValue::Double(_) => "double",
        PointValue::String(_) => "string",
        PointValue::DoubleArray(_) => "double_array",
        PointValue::Int32Array(_) => "int32_array",
        PointValue::Structure(_) => "structure",
    }
}

fn quality_name(quality: PointQuality) -> &'static str {
    match quality {
        PointQuality::Good => "good",
        PointQuality::Uncertain => "uncertain",
        PointQuality::Bad => "bad",
    }
}

fn value_to_json(value: &PointValue) -> Value {
    match value {
        PointValue::Boolean(value) => Value::Bool(*value),
        PointValue::Int32(value) => Value::from(*value),
        PointValue::Int64(value) => Value::from(*value),
        PointValue::Double(value) => Value::from(*value),
        PointValue::String(value) => Value::String(value.clone()),
        PointValue::DoubleArray(values) => {
            Value::Array(values.iter().map(|value| Value::from(*value)).collect())
        }
        PointValue::Int32Array(values) => {
            Value::Array(values.iter().map(|value| Value::from(*value)).collect())
        }
        PointValue::Structure(structure) => structure_value_to_json(structure),
    }
}

fn structure_value_to_json(structure: &comm_core::StructureValue) -> Value {
    let mut object = Map::new();
    for field in &structure.fields {
        let value = match &field.value {
            comm_core::StructureFieldValue::Boolean(v) => Value::from(*v),
            comm_core::StructureFieldValue::Int32(v) => Value::from(*v),
            comm_core::StructureFieldValue::Int64(v) => Value::from(*v),
            comm_core::StructureFieldValue::Double(v) => Value::from(*v),
            comm_core::StructureFieldValue::String(v) => Value::String(v.clone()),
            comm_core::StructureFieldValue::DoubleArray(values) => {
                Value::Array(values.iter().map(|value| Value::from(*value)).collect())
            }
            comm_core::StructureFieldValue::Int32Array(values) => {
                Value::Array(values.iter().map(|value| Value::from(*value)).collect())
            }
            comm_core::StructureFieldValue::Structure(v) => structure_value_to_json(v),
            comm_core::StructureFieldValue::StructureArray(values) => {
                Value::Array(values.iter().map(structure_value_to_json).collect())
            }
            comm_core::StructureFieldValue::Null => Value::Null,
        };
        object.insert(field.name.clone(), value);
    }
    Value::Object(object)
}

fn unix_millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// 编码一条点位状态为 MQTT payload。
pub fn encode(state: &PointState) -> String {
    let mut object = Map::new();
    object.insert("value".into(), value_to_json(&state.value));
    object.insert("type".into(), Value::String(type_name(&state.value).into()));
    object.insert(
        "quality".into(),
        Value::String(quality_name(state.quality).into()),
    );
    object.insert("ts_ms".into(), Value::from(unix_millis(state.timestamp)));
    object.insert("revision".into(), Value::from(state.revision));
    Value::Object(object).to_string()
}

/// 从下行 payload 解码出目标点位的新值。
///
/// `current` 是 `PointStore` 里的现有值，决定目标类型；类型对不上直接报错，
/// 不做隐式截断（`3.7` 写进 Int32 会被截成 3，在现场是难查的错值）。
pub fn decode_value(payload: &str, current: &PointValue) -> Result<PointValue> {
    let trimmed = payload.trim();
    if trimmed.is_empty() {
        bail!("payload 为空");
    }

    // 有 `{` 开头就按 JSON 对象取 `value`；否则整段当裸值（含 JSON 标量）。
    let raw: Value = if trimmed.starts_with('{') {
        let object: Value = serde_json::from_str(trimmed)
            .with_context(|| format!("payload 不是合法 JSON: {trimmed}"))?;
        object
            .get("value")
            .cloned()
            .with_context(|| format!("payload 缺少 value 字段: {trimmed}"))?
    } else {
        serde_json::from_str(trimmed)
            .unwrap_or_else(|_| Value::String(trimmed.trim_matches('"').to_owned()))
    };

    convert(raw, current).with_context(|| {
        format!(
            "payload 与点位类型 {} 不匹配: {trimmed}",
            type_name(current)
        )
    })
}

fn convert(raw: Value, current: &PointValue) -> Result<PointValue> {
    Ok(match current {
        PointValue::Boolean(_) => PointValue::Boolean(as_bool(&raw)?),
        PointValue::Int32(_) => PointValue::Int32(as_i32(&raw)?),
        PointValue::Int64(_) => PointValue::Int64(as_i64(&raw)?),
        PointValue::Double(_) => PointValue::Double(as_f64(&raw)?),
        PointValue::String(_) => PointValue::String(as_string(&raw)?),
        PointValue::DoubleArray(_) => PointValue::DoubleArray(as_array(&raw, as_f64)?),
        PointValue::Int32Array(_) => PointValue::Int32Array(as_array(&raw, as_i32)?),
        PointValue::Structure(current) => PointValue::Structure(convert_structure(&raw, current)?),
    })
}

/// 整值结构对象：字段集合与类型必须与当前结构值完全一致。
///
/// 字段顺序按当前结构定义重排；缺少字段、未知字段或字段类型不匹配都直接拒绝，
/// 不做部分合并（与 OPC UA 结构写入的整值覆盖语义一致）。
fn convert_structure(raw: &Value, current: &StructureValue) -> Result<StructureValue> {
    let Value::Object(object) = raw else {
        bail!("结构点位需要 JSON 对象");
    };
    for key in object.keys() {
        anyhow::ensure!(
            current.fields.iter().any(|field| &field.name == key),
            "未知结构字段 {key}"
        );
    }
    let mut fields = Vec::with_capacity(current.fields.len());
    for field in &current.fields {
        if matches!(field.value, StructureFieldValue::Null) {
            let value = match object.get(&field.name) {
                None | Some(Value::Null) => StructureFieldValue::Null,
                Some(_) => bail!(
                    "结构字段 {} 当前为空（可选字段），缺少类型模板，无法解码非空输入",
                    field.name
                ),
            };
            fields.push(StructureField {
                name: field.name.clone(),
                value,
            });
            continue;
        }
        let raw_field = object
            .get(&field.name)
            .with_context(|| format!("缺少结构字段 {}", field.name))?;
        let value = match &field.value {
            StructureFieldValue::Boolean(_) => StructureFieldValue::Boolean(as_bool(raw_field)?),
            StructureFieldValue::Int32(_) => StructureFieldValue::Int32(as_i32(raw_field)?),
            StructureFieldValue::Int64(_) => StructureFieldValue::Int64(as_i64(raw_field)?),
            StructureFieldValue::Double(_) => StructureFieldValue::Double(as_f64(raw_field)?),
            StructureFieldValue::String(_) => StructureFieldValue::String(as_string(raw_field)?),
            StructureFieldValue::DoubleArray(_) => {
                StructureFieldValue::DoubleArray(as_array(raw_field, as_f64)?)
            }
            StructureFieldValue::Int32Array(_) => {
                StructureFieldValue::Int32Array(as_array(raw_field, as_i32)?)
            }
            StructureFieldValue::Structure(template) => {
                StructureFieldValue::Structure(Box::new(convert_structure(raw_field, template)?))
            }
            StructureFieldValue::StructureArray(templates) => {
                let Value::Array(items) = raw_field else {
                    bail!("结构字段 {} 必须是 JSON 对象数组", field.name);
                };
                if items.is_empty() {
                    StructureFieldValue::StructureArray(Vec::new())
                } else {
                    let template = templates.as_slice().first().with_context(|| {
                        format!(
                            "结构数组字段 {} 当前为空数组，缺少元素模板，无法解码",
                            field.name
                        )
                    })?;
                    let mut values = Vec::with_capacity(items.len());
                    for item in items {
                        values.push(
                            convert_structure(item, template).with_context(|| {
                                format!("结构数组字段 {} 的元素无效", field.name)
                            })?,
                        );
                    }
                    StructureFieldValue::StructureArray(values)
                }
            }
            StructureFieldValue::Null => unreachable!("已在循环开头处理 Null 模板"),
        };
        fields.push(StructureField {
            name: field.name.clone(),
            value,
        });
    }
    Ok(StructureValue { fields })
}

fn as_bool(raw: &Value) -> Result<bool> {
    match raw {
        Value::Bool(value) => Ok(*value),
        Value::Number(number) => Ok(number.as_i64().unwrap_or(0) != 0),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "on" => Ok(true),
            "false" | "0" | "off" => Ok(false),
            other => bail!("不是布尔值: {other}"),
        },
        other => bail!("不是布尔值: {other}"),
    }
}

fn as_i64(raw: &Value) -> Result<i64> {
    match raw {
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                return Ok(value);
            }
            let value = number
                .as_f64()
                .with_context(|| format!("不是整数: {number}"))?;
            // 整数值浮点（如 42.0）可接受，但超出 i64 范围一律拒绝，避免 `as i64`
            // 静默饱和成 i64::MAX/MIN（如 1e20），与字符串路径 parse::<i64>() 的
            // 严格语义一致。注：浮点字面量在 serde_json 解析阶段即按 f64 舍入，
            // 超过 2^53 的十进制整数精度损失发生在解析期，需整数字面量或字符串传入。
            anyhow::ensure!(
                value.is_finite() && value.fract() == 0.0,
                "不是整数: {number}"
            );
            anyhow::ensure!(
                value >= i64::MIN as f64 && value < 9223372036854775808.0,
                "超出 Int64 范围: {number}"
            );
            Ok(value as i64)
        }
        Value::String(text) => text
            .trim()
            .parse::<i64>()
            .with_context(|| format!("不是整数: {text}")),
        other => bail!("不是整数: {other}"),
    }
}

fn as_i32(raw: &Value) -> Result<i32> {
    let value = as_i64(raw)?;
    i32::try_from(value).with_context(|| format!("超出 Int32 范围: {value}"))
}

fn as_f64(raw: &Value) -> Result<f64> {
    match raw {
        Value::Number(number) => number.as_f64().context("不是数字"),
        Value::String(text) => text
            .trim()
            .parse::<f64>()
            .with_context(|| format!("不是数字: {text}")),
        other => bail!("不是数字: {other}"),
    }
}

fn as_string(raw: &Value) -> Result<String> {
    match raw {
        Value::String(text) => Ok(text.clone()),
        Value::Bool(value) => Ok(value.to_string()),
        Value::Number(number) => Ok(number.to_string()),
        other => bail!("不是可转成字符串的标量: {other}"),
    }
}

fn as_array<T>(raw: &Value, convert: impl Fn(&Value) -> Result<T>) -> Result<Vec<T>> {
    let Value::Array(items) = raw else {
        bail!("不是数组: {raw}");
    };
    items.iter().map(convert).collect()
}

#[cfg(test)]
mod tests {
    use super::{decode_value, encode};
    use comm_core::{PointQuality, PointState, PointValue};
    use std::time::{Duration, UNIX_EPOCH};

    fn state(value: PointValue) -> PointState {
        PointState {
            id: "Process.Pressure".into(),
            value,
            quality: PointQuality::Good,
            timestamp: UNIX_EPOCH + Duration::from_millis(1_763_500_000_000),
            received_at_mono: std::time::Instant::now(),
            received_at_wall: UNIX_EPOCH + Duration::from_millis(1_763_500_000_000),
            revision: 7,
        }
    }

    #[test]
    fn encode_carries_type_quality_and_time() {
        let payload = encode(&state(PointValue::Double(1.25)));
        let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(parsed["value"], serde_json::json!(1.25));
        assert_eq!(parsed["type"], "double");
        assert_eq!(parsed["quality"], "good");
        assert_eq!(parsed["ts_ms"], 1_763_500_000_000_u64);
        assert_eq!(parsed["revision"], 7);
    }

    #[test]
    fn decode_accepts_json_and_bare_payloads() {
        let current = PointValue::Double(0.0);
        assert_eq!(
            decode_value(r#"{"value":1.5}"#, &current).unwrap(),
            PointValue::Double(1.5)
        );
        assert_eq!(
            decode_value("2.5", &current).unwrap(),
            PointValue::Double(2.5)
        );
        assert_eq!(
            decode_value(r#"{"value":"3.5"}"#, &current).unwrap(),
            PointValue::Double(3.5)
        );

        let boolean = PointValue::Boolean(false);
        assert_eq!(
            decode_value("true", &boolean).unwrap(),
            PointValue::Boolean(true)
        );
        assert_eq!(
            decode_value("0", &boolean).unwrap(),
            PointValue::Boolean(false)
        );

        let text = PointValue::String(String::new());
        assert_eq!(
            decode_value("hello", &text).unwrap(),
            PointValue::String("hello".into())
        );
    }

    #[test]
    fn decode_arrays_and_int_ranges() {
        let doubles = PointValue::DoubleArray(vec![]);
        assert_eq!(
            decode_value("[1,2.5]", &doubles).unwrap(),
            PointValue::DoubleArray(vec![1.0, 2.5])
        );

        let ints = PointValue::Int32Array(vec![]);
        assert_eq!(
            decode_value("[1,2]", &ints).unwrap(),
            PointValue::Int32Array(vec![1, 2])
        );
        assert_eq!(
            decode_value("42", &PointValue::Int64(0)).unwrap(),
            PointValue::Int64(42)
        );
    }

    fn structure_value() -> PointValue {
        PointValue::Structure(comm_core::StructureValue {
            fields: vec![
                comm_core::StructureField {
                    name: "Kp".into(),
                    value: comm_core::StructureFieldValue::Double(1.0),
                },
                comm_core::StructureField {
                    name: "Enabled".into(),
                    value: comm_core::StructureFieldValue::Boolean(true),
                },
                comm_core::StructureField {
                    name: "Count".into(),
                    value: comm_core::StructureFieldValue::Int64(10),
                },
                comm_core::StructureField {
                    name: "Name".into(),
                    value: comm_core::StructureFieldValue::String("pid".into()),
                },
                comm_core::StructureField {
                    name: "Mode".into(),
                    value: comm_core::StructureFieldValue::Int32(1),
                },
            ],
        })
    }

    #[test]
    fn structure_encodes_as_object_and_accepts_downlink_object() {
        let current = structure_value();
        let encoded = encode(&state(current.clone()));
        let parsed: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(parsed["type"], "structure");
        assert_eq!(
            parsed["value"],
            serde_json::json!({"Kp":1.0,"Enabled":true,"Count":10,"Name":"pid","Mode":1})
        );

        let payload = r#"{"value":{"Name":"pid-2","Mode":0,"Kp":2.5,"Enabled":false,"Count":42}}"#;
        assert_eq!(
            decode_value(payload, &current).unwrap(),
            PointValue::Structure(comm_core::StructureValue {
                fields: vec![
                    comm_core::StructureField {
                        name: "Kp".into(),
                        value: comm_core::StructureFieldValue::Double(2.5),
                    },
                    comm_core::StructureField {
                        name: "Enabled".into(),
                        value: comm_core::StructureFieldValue::Boolean(false),
                    },
                    comm_core::StructureField {
                        name: "Count".into(),
                        value: comm_core::StructureFieldValue::Int64(42),
                    },
                    comm_core::StructureField {
                        name: "Name".into(),
                        value: comm_core::StructureFieldValue::String("pid-2".into()),
                    },
                    comm_core::StructureField {
                        name: "Mode".into(),
                        value: comm_core::StructureFieldValue::Int32(0),
                    },
                ],
            })
        );

        for invalid in [
            r#"{"value":1}"#,
            r#"{"value":{"Kp":2.5}}"#,
            r#"{"value":{"Kp":2.5,"Enabled":false,"Count":42,"Name":"pid-2","Mode":0,"Extra":1}}"#,
            r#"{"value":{"Kp":"bad","Enabled":false,"Count":42,"Name":"pid-2","Mode":0}}"#,
            r#"{"value":{"Kp":2.5,"Enabled":false,"Count":42,"Name":"pid-2","Mode":3000000000}}"#,
        ] {
            assert!(
                decode_value(invalid, &current).is_err(),
                "非法结构下行应被拒绝: {invalid}"
            );
        }
    }

    #[test]
    fn nested_structure_encodes_and_decodes_recursively() {
        let nested_structure = |x: f64| {
            PointValue::Structure(comm_core::StructureValue {
                fields: vec![comm_core::StructureField {
                    name: "Inner".into(),
                    value: comm_core::StructureFieldValue::Structure(Box::new(
                        comm_core::StructureValue {
                            fields: vec![comm_core::StructureField {
                                name: "X".into(),
                                value: comm_core::StructureFieldValue::Double(x),
                            }],
                        },
                    )),
                }],
            })
        };
        let current = nested_structure(1.0);
        let encoded = encode(&state(current.clone()));
        let parsed: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(parsed["value"], serde_json::json!({"Inner":{"X":1.0}}));

        let payload = r#"{"value":{"Inner":{"X":2.5}}}"#;
        assert_eq!(
            decode_value(payload, &current).unwrap(),
            nested_structure(2.5)
        );

        for invalid in [
            r#"{"value":{"Inner":1}}"#,
            r#"{"value":{"Inner":{}}}"#,
            r#"{"value":{"Inner":{"X":"bad"}}}"#,
            r#"{"value":{"Inner":{"X":1.0,"Extra":1}}}"#,
        ] {
            assert!(
                decode_value(invalid, &current).is_err(),
                "非法嵌套结构下行应被拒绝: {invalid}"
            );
        }
    }

    #[test]
    fn structure_array_fields_encode_and_decode() {
        let current = PointValue::Structure(comm_core::StructureValue {
            fields: vec![
                comm_core::StructureField {
                    name: "Curve".into(),
                    value: comm_core::StructureFieldValue::DoubleArray(vec![1.0, 2.5]),
                },
                comm_core::StructureField {
                    name: "Codes".into(),
                    value: comm_core::StructureFieldValue::Int32Array(vec![3, -4]),
                },
            ],
        });
        let encoded = encode(&state(current.clone()));
        let parsed: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            parsed["value"],
            serde_json::json!({"Curve":[1.0,2.5],"Codes":[3,-4]})
        );

        let payload = r#"{"value":{"Curve":[4.5,5],"Codes":[6,-7]}}"#;
        assert_eq!(
            decode_value(payload, &current).unwrap(),
            PointValue::Structure(comm_core::StructureValue {
                fields: vec![
                    comm_core::StructureField {
                        name: "Curve".into(),
                        value: comm_core::StructureFieldValue::DoubleArray(vec![4.5, 5.0]),
                    },
                    comm_core::StructureField {
                        name: "Codes".into(),
                        value: comm_core::StructureFieldValue::Int32Array(vec![6, -7]),
                    },
                ],
            })
        );

        for invalid in [
            r#"{"value":{"Curve":1.0,"Codes":[6]}}"#,
            r#"{"value":{"Curve":[1.0],"Codes":7}}"#,
            r#"{"value":{"Curve":[1.0,"bad"],"Codes":[6]}}"#,
            r#"{"value":{"Curve":[1.0],"Codes":[1.5]}}"#,
            r#"{"value":{"Curve":[1.0],"Codes":[2147483648]}}"#,
        ] {
            assert!(
                decode_value(invalid, &current).is_err(),
                "非法结构数组下行应被拒绝: {invalid}"
            );
        }
    }

    #[test]
    fn int64_float_fallback_rejects_out_of_range_saturation() {
        let current = PointValue::Int64(0);
        // 超出 Int64 范围的整数值浮点必须拒绝，不能 `as i64` 静默饱和成 i64::MAX/MIN。
        assert!(decode_value("1e20", &current).is_err());
        assert!(decode_value("9223372036854775808.0", &current).is_err()); // 2^63
        assert!(decode_value("-1e20", &current).is_err());
        // 带小数部分的浮点仍拒绝。
        assert!(decode_value("3.7", &current).is_err());
        // 可精确表示的整数值浮点与整数仍正常接受。
        assert_eq!(
            decode_value("42.0", &current).unwrap(),
            PointValue::Int64(42)
        );
        assert_eq!(
            decode_value("9007199254740992.0", &current).unwrap(), // 2^53 可精确表示
            PointValue::Int64(9007199254740992)
        );
        assert_eq!(
            decode_value("-9223372036854775808", &current).unwrap(), // i64::MIN
            PointValue::Int64(i64::MIN)
        );
        assert_eq!(
            decode_value("9007199254740993", &current).unwrap(), // 整数字面量按 i64 精确解析
            PointValue::Int64(9007199254740993)
        );
        // 结构内 Int64 字段走同一 as_i64，同样拒绝饱和。
        let structure = PointValue::Structure(comm_core::StructureValue {
            fields: vec![comm_core::StructureField {
                name: "Count".into(),
                value: comm_core::StructureFieldValue::Int64(0),
            }],
        });
        assert!(decode_value(r#"{"Count":1e20}"#, &structure).is_err());
    }

    #[test]
    fn nested_structure_array_fields_encode_and_decode() {
        let value = |name: &str, gain: f64| comm_core::StructureValue {
            fields: vec![
                comm_core::StructureField {
                    name: "Name".into(),
                    value: comm_core::StructureFieldValue::String(name.into()),
                },
                comm_core::StructureField {
                    name: "Gain".into(),
                    value: comm_core::StructureFieldValue::Double(gain),
                },
            ],
        };
        let current = PointValue::Structure(comm_core::StructureValue {
            fields: vec![comm_core::StructureField {
                name: "Devices".into(),
                value: comm_core::StructureFieldValue::StructureArray(vec![value("A", 1.0)]),
            }],
        });
        let encoded = encode(&state(current.clone()));
        let parsed: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            parsed["value"],
            serde_json::json!({"Devices":[{"Name":"A","Gain":1.0}]})
        );

        let payload = r#"{"value":{"Devices":[{"Name":"B","Gain":2.5},{"Name":"C","Gain":3.0}]}}"#;
        assert_eq!(
            decode_value(payload, &current).unwrap(),
            PointValue::Structure(comm_core::StructureValue {
                fields: vec![comm_core::StructureField {
                    name: "Devices".into(),
                    value: comm_core::StructureFieldValue::StructureArray(vec![
                        value("B", 2.5),
                        value("C", 3.0),
                    ]),
                }],
            })
        );
        assert_eq!(
            decode_value(r#"{"value":{"Devices":[]}}"#, &current).unwrap(),
            PointValue::Structure(comm_core::StructureValue {
                fields: vec![comm_core::StructureField {
                    name: "Devices".into(),
                    value: comm_core::StructureFieldValue::StructureArray(Vec::new()),
                }],
            })
        );

        // 当前为空数组时缺少元素模板：仅允许空数组，非空输入必须明确报错。
        let empty_current = PointValue::Structure(comm_core::StructureValue {
            fields: vec![comm_core::StructureField {
                name: "Devices".into(),
                value: comm_core::StructureFieldValue::StructureArray(Vec::new()),
            }],
        });
        assert!(
            decode_value(
                r#"{"value":{"Devices":[{"Name":"A","Gain":1.0}]}}"#,
                &empty_current
            )
            .is_err()
        );
        assert_eq!(
            decode_value(r#"{"value":{"Devices":[]}}"#, &empty_current).unwrap(),
            empty_current
        );

        for invalid in [
            r#"{"value":{"Devices":{"Name":"A","Gain":1.0}}}"#,
            r#"{"value":{"Devices":["bad"]}}"#,
            r#"{"value":{"Devices":[{"Name":"A"}]}}"#,
            r#"{"value":{"Devices":[{"Name":"A","Gain":"bad"}]}}"#,
            r#"{"value":{"Devices":[{"Name":"A","Gain":1.0,"Extra":1}]}}"#,
        ] {
            assert!(
                decode_value(invalid, &current).is_err(),
                "非法嵌套结构数组下行应被拒绝: {invalid}"
            );
        }
    }

    #[test]
    fn optional_structure_null_fields_encode_and_decode() {
        let structure = |gain: Option<f64>| {
            PointValue::Structure(comm_core::StructureValue {
                fields: vec![
                    comm_core::StructureField {
                        name: "Name".into(),
                        value: comm_core::StructureFieldValue::String("dev".into()),
                    },
                    comm_core::StructureField {
                        name: "Gain".into(),
                        value: gain.map_or(
                            comm_core::StructureFieldValue::Null,
                            comm_core::StructureFieldValue::Double,
                        ),
                    },
                ],
            })
        };
        let encoded = encode(&state(structure(None)));
        let parsed: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            parsed["value"],
            serde_json::json!({"Name":"dev","Gain":null})
        );

        // 当前值提供类型模板时可写入非空值。
        assert_eq!(
            decode_value(
                r#"{"value":{"Name":"dev","Gain":2.5}}"#,
                &structure(Some(1.0))
            )
            .unwrap(),
            structure(Some(2.5))
        );
        // 当前可选字段为空时缺少类型模板：可保持 null，非空输入明确报错。
        assert_eq!(
            decode_value(r#"{"value":{"Name":"dev","Gain":null}}"#, &structure(None)).unwrap(),
            structure(None)
        );
        assert!(decode_value(r#"{"value":{"Name":"dev","Gain":2.5}}"#, &structure(None)).is_err());
    }

    #[test]
    fn type_mismatch_is_rejected_not_truncated() {
        // 小数写进 Int32：宁可报错，也不静默截断成 3。
        assert!(decode_value("3.7", &PointValue::Int32(0)).is_err());
        assert!(decode_value("abc", &PointValue::Int32(0)).is_err());
        // 超出 Int32 的整数也必须拒绝，不能 `as` 回绕成负数。
        assert!(decode_value("3000000000", &PointValue::Int32(0)).is_err());
        assert!(decode_value("[2147483648]", &PointValue::Int32Array(vec![])).is_err());
        assert!(decode_value(r#"{"value":1}"#, &PointValue::String(String::new())).is_ok());
        assert!(decode_value("", &PointValue::Double(0.0)).is_err());
        assert!(decode_value(r#"{"x":1}"#, &PointValue::Double(0.0)).is_err());
    }
}
