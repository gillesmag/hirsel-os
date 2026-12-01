use super::parser::tokenize;
use serde_json::{Map, Value, json};

fn val_as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse::<f64>().ok(),
        _ => None,
    }
}

pub(super) fn val_as_str(v: &Value) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else if let Some(f) = n.as_f64() {
                format!("{f:.2}").trim_end_matches('0').trim_end_matches('.').to_string()
            } else {
                n.to_string()
            }
        }
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn cmp_values(field_val: &Value, op: &str, rhs_str: &str) -> bool {
    let lhs_num = val_as_f64(field_val);
    let rhs_num = rhs_str.parse::<f64>().ok();
    match op {
        "==" | "=" => {
            if let (Some(a), Some(b)) = (lhs_num, rhs_num) {
                (a - b).abs() < 1e-9
            } else {
                val_as_str(field_val).eq_ignore_ascii_case(rhs_str)
            }
        }
        "!=" => {
            if let (Some(a), Some(b)) = (lhs_num, rhs_num) {
                (a - b).abs() >= 1e-9
            } else {
                !val_as_str(field_val).eq_ignore_ascii_case(rhs_str)
            }
        }
        ">" => match (lhs_num, rhs_num) {
            (Some(a), Some(b)) => a > b,
            _ => val_as_str(field_val).as_str() > rhs_str,
        },
        ">=" => match (lhs_num, rhs_num) {
            (Some(a), Some(b)) => a >= b,
            _ => val_as_str(field_val).as_str() >= rhs_str,
        },
        "<" => match (lhs_num, rhs_num) {
            (Some(a), Some(b)) => a < b,
            _ => val_as_str(field_val).as_str() < rhs_str,
        },
        "<=" => match (lhs_num, rhs_num) {
            (Some(a), Some(b)) => a <= b,
            _ => val_as_str(field_val).as_str() <= rhs_str,
        },
        "contains" | "~=" => val_as_str(field_val)
            .to_ascii_lowercase()
            .contains(&rhs_str.to_ascii_lowercase()),
        _ => false,
    }
}

pub fn apply_pipeline(mut val: Value, stages: &[String]) -> Result<(Value, bool), String> {
    let mut force_json = false;
    for stage in stages {
        let toks = tokenize(stage);
        let Some(op) = toks.first().map(|s| s.as_str()) else {
            continue;
        };
        match op {
            "where" => {
                if toks.len() < 4 {
                    return Err("usage: | where <field> <==|!=|>|>=|<|<=|contains> <value>".to_string());
                }
                let field = &toks[1];
                let cmp = toks[2].as_str();
                let rhs = toks[3..].join(" ");
                let items = match val {
                    Value::Array(arr) => arr,
                    other => vec![other],
                };
                let filtered: Vec<Value> = items
                    .into_iter()
                    .filter(|item| {
                        item.get(field)
                            .map(|fv| cmp_values(fv, cmp, &rhs))
                            .unwrap_or(false)
                    })
                    .collect();
                val = Value::Array(filtered);
            }
            "sort" | "sort-by" => {
                let Some(field) = toks.get(1) else {
                    return Err("usage: | sort <field> [asc|desc]".to_string());
                };
                let desc = toks
                    .get(2)
                    .map(|s| s.eq_ignore_ascii_case("desc") || s == "-r")
                    .unwrap_or(false);
                if let Value::Array(mut arr) = val {
                    arr.sort_by(|a, b| {
                        let fa = a.get(field);
                        let fb = b.get(field);
                        let ord = match (fa.and_then(val_as_f64), fb.and_then(val_as_f64)) {
                            (Some(na), Some(nb)) => {
                                na.partial_cmp(&nb).unwrap_or(std::cmp::Ordering::Equal)
                            }
                            _ => {
                                let sa = fa.map(val_as_str).unwrap_or_default();
                                let sb = fb.map(val_as_str).unwrap_or_default();
                                sa.cmp(&sb)
                            }
                        };
                        if desc { ord.reverse() } else { ord }
                    });
                    val = Value::Array(arr);
                }
            }
            "select" => {
                if toks.len() < 2 {
                    return Err("usage: | select <col1,col2,...>".to_string());
                }
                let fields: Vec<String> = toks[1..]
                    .iter()
                    .flat_map(|t| t.split(','))
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                let project = |item: Value| -> Value {
                    let mut out = Map::new();
                    for f in &fields {
                        out.insert(f.clone(), item.get(f).cloned().unwrap_or(Value::Null));
                    }
                    Value::Object(out)
                };
                val = match val {
                    Value::Array(arr) => Value::Array(arr.into_iter().map(project).collect()),
                    other => project(other),
                };
            }
            "first" | "head" => {
                let n = toks.get(1).and_then(|s| s.parse::<usize>().ok()).unwrap_or(5);
                if let Value::Array(arr) = val {
                    val = Value::Array(arr.into_iter().take(n).collect());
                }
            }
            "last" | "tail" => {
                let n = toks.get(1).and_then(|s| s.parse::<usize>().ok()).unwrap_or(5);
                if let Value::Array(arr) = val {
                    let start = arr.len().saturating_sub(n);
                    val = Value::Array(arr.into_iter().skip(start).collect());
                }
            }
            "count" => {
                let count = match &val {
                    Value::Array(a) => a.len(),
                    Value::Object(m) => m.len(),
                    Value::Null => 0,
                    _ => 1,
                };
                val = json!({ "count": count });
            }
            "get" => {
                let Some(field) = toks.get(1) else {
                    return Err("usage: | get <field>".to_string());
                };
                val = match val {
                    Value::Array(arr) => Value::Array(
                        arr.into_iter()
                            .map(|item| item.get(field).cloned().unwrap_or(Value::Null))
                            .collect(),
                    ),
                    other => other.get(field).cloned().unwrap_or(Value::Null),
                };
            }
            "json" => {
                force_json = true;
            }
            other => {
                return Err(format!("unknown pipeline stage `{other}` (try: where, sort, select, first, last, count, get, json)"));
            }
        }
    }
    Ok((val, force_json))
}

