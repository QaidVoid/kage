//! Render native settings fields for managed settings and configuration conversion.
#![cfg(target_os = "linux")]

use serde_json::{Map, Value as Data};
use stav::{SchemaField, SchemaIndex, Value};
use std::path::Path;

pub(super) fn source(
    role: super::Role<'_>,
    schema: &str,
    fields: &Map<String, Data>,
) -> Option<String> {
    let root = Path::new("input");
    let entry = Path::new("entry.stav");
    let loader = stav::MemoryLoader::new().with_file(root.join(entry), "");
    let (host, spec) = super::api::host(role, schema, loader, root, entry);
    let checked = stav::check(&host, &spec).ok()?;
    let value = Converter {
        schema: checked.schema(),
        root,
    }
    .structure("Root", fields)?;
    checked
        .render_stav_source(
            &root.join("output.stav"),
            &value,
            &stav::Limits::default(),
            stav::Edition::FIRST,
        )
        .ok()
}

/// Converts only the type spellings used by kage's settings schemas.
struct Converter<'a> {
    schema: SchemaIndex,
    root: &'a Path,
}

impl Converter<'_> {
    fn structure(&self, name: &str, map: &Map<String, Data>) -> Option<Value> {
        let decl = self.schema.structs.iter().find(|s| s.name == name)?;
        Some(Value::Struct {
            name: name.to_owned(),
            fields: self.fields(&decl.fields, map)?,
        })
    }

    fn fields(
        &self,
        decl: &[SchemaField],
        map: &Map<String, Data>,
    ) -> Option<Vec<(String, Value)>> {
        let mut fields = Vec::new();
        for field in decl.iter().filter(|f| !f.hidden) {
            let key = field.key.as_ref().unwrap_or(&field.name);
            if let Some(data) = map.get(key) {
                fields.push((key.clone(), self.value(field.ty.trim(), data)?));
            }
        }
        (fields.len() == map.len()).then_some(fields)
    }

    fn value(&self, ty: &str, data: &Data) -> Option<Value> {
        let inner = |prefix| ty.strip_prefix(prefix)?.strip_suffix('>').map(str::trim);
        if let Some(t) = inner("Option<") {
            return if data.is_null() {
                Some(Value::None)
            } else {
                self.value(t, data)
            };
        }
        if let Some(t) = inner("List<") {
            return Some(Value::List(
                data.as_array()?
                    .iter()
                    .map(|item| self.value(t, item))
                    .collect::<Option<_>>()?,
            ));
        }
        if let Some(t) = inner("Map<") {
            let (_, item) = t.split_once(',')?;
            let mut fields = data
                .as_object()?
                .iter()
                .map(|(k, v)| Some((k.clone(), self.value(item.trim(), v)?)))
                .collect::<Option<Vec<_>>>()?;
            fields.sort_by(|a, b| a.0.cmp(&b.0));
            return Some(Value::Map(fields));
        }
        Some(match ty {
            "Bool" => Value::Bool(data.as_bool()?),
            "Int" => Value::Int(data.as_i64()?),
            "Float" => {
                let magnitude = data
                    .as_u64()
                    .or_else(|| data.as_i64().map(i64::unsigned_abs));
                if magnitude.is_some_and(|n| {
                    n != 0
                        && u64::BITS - n.leading_zeros() - n.trailing_zeros() > f64::MANTISSA_DIGITS
                }) {
                    return None;
                }
                Value::Float(data.as_f64()?)
            }
            "Str" => Value::Str(data.as_str()?.to_owned()),
            "Bytes" => Value::Bytes(
                data.as_array()?
                    .iter()
                    .map(|n| u8::try_from(n.as_u64()?).ok())
                    .collect::<Option<_>>()?,
            ),
            "Path" => Value::Path {
                root: self.root.to_owned(),
                rel: data.as_str()?.trim_start_matches("./").to_owned(),
            },
            "CommandId" => Value::Symbol {
                ty: ty.to_owned(),
                text: data.as_str()?.to_owned(),
            },
            _ => {
                if let Some(sum) = self.schema.sums.iter().find(|sum| sum.name == ty) {
                    let (name, payload) = if let Some(name) = data.as_str() {
                        (name, None)
                    } else {
                        let map = data.as_object()?;
                        if map.len() != 1 {
                            return None;
                        }
                        let (name, payload) = map.iter().next()?;
                        (name.as_str(), Some(payload.as_object()?))
                    };
                    let decl = sum.variants.iter().find(|v| v.name == name)?;
                    let fields = match (&decl.fields, payload) {
                        (Some(decl), Some(map)) => Some(self.fields(decl, map)?),
                        (None, None) => None,
                        _ => return None,
                    };
                    Value::Variant {
                        ty: ty.to_owned(),
                        name: name.to_owned(),
                        fields,
                    }
                } else {
                    self.structure(ty, data.as_object()?)?
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_fields_accept_exact_integers_and_refuse_rounding() {
        let render = |n: u64| {
            let fields = Map::from_iter([("n".into(), Data::from(n))]);
            source(
                super::super::Role::Managed,
                "struct Root { n: Float }",
                &fields,
            )
        };
        assert_eq!(render(3).as_deref(), Some("n = 3.0\n"));
        assert!(render(9_007_199_254_740_993).is_none());
    }
}
