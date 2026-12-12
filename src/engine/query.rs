//! List queries: filtering, sorting, projection and cursor pagination.
//!
//! Query string grammar (all parameters optional):
//!
//! ```text
//! limit=50                          page size (1..=1000, default 50)
//! cursor=<opaque>                   from the previous page's meta.nextCursor
//! sort=-_createdAt,name             comma-separated; '-' means descending
//! filter[status]=active             equality
//! filter[age][gte]=18               ops: eq ne gt gte lt lte in nin contains prefix exists
//! filter[address.city]=Paris        dot paths reach into nested objects
//! fields=name,email                 return only these data fields
//! ```
//!
//! Data fields are referenced by name. Record metadata is referenced with a
//! leading underscore: `_id`, `_createdAt`, `_updatedAt`, `_version`.
//! Filter values are parsed as JSON when possible (`18`, `true`, `null`,
//! `"18"`), otherwise taken as strings.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Map, Value, json};
use std::cmp::Ordering;

use crate::engine::model::RecordFile;
use crate::error::{ApiError, ApiResult};

#[derive(Debug, Clone, PartialEq)]
pub enum Field {
    Id,
    CreatedAt,
    UpdatedAt,
    Version,
    Data(Vec<String>),
}

impl Field {
    fn parse(s: &str) -> ApiResult<Self> {
        Ok(match s {
            "_id" => Field::Id,
            "_createdAt" => Field::CreatedAt,
            "_updatedAt" => Field::UpdatedAt,
            "_version" => Field::Version,
            _ if s.starts_with('_') => {
                return Err(ApiError::bad_request(format!(
                    "Unknown metadata field '{s}'; use _id, _createdAt, _updatedAt or _version"
                )));
            }
            _ => {
                let parts: Vec<String> = s.split('.').map(str::to_string).collect();
                if s.is_empty() || s.len() > 256 || parts.iter().any(|p| p.is_empty()) {
                    return Err(ApiError::bad_request(format!("Invalid field path '{s}'")));
                }
                Field::Data(parts)
            }
        })
    }

    pub fn get<'a>(&self, rec: &'a RecordFile) -> Option<std::borrow::Cow<'a, Value>> {
        use std::borrow::Cow;
        match self {
            Field::Id => Some(Cow::Owned(Value::String(rec.id.clone()))),
            Field::CreatedAt => Some(Cow::Owned(Value::String(rec.created_at.clone()))),
            Field::UpdatedAt => Some(Cow::Owned(Value::String(rec.updated_at.clone()))),
            Field::Version => Some(Cow::Owned(Value::from(rec.version))),
            Field::Data(path) => {
                let mut cur = rec.data.get(&path[0])?;
                for p in &path[1..] {
                    cur = match cur {
                        Value::Object(m) => m.get(p)?,
                        Value::Array(a) => a.get(p.parse::<usize>().ok()?)?,
                        _ => return None,
                    };
                }
                Some(Cow::Borrowed(cur))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterOp {
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
    In,
    Nin,
    Contains,
    Prefix,
    Exists,
}

impl FilterOp {
    fn parse(s: &str) -> ApiResult<Self> {
        Ok(match s {
            "eq" => Self::Eq,
            "ne" => Self::Ne,
            "gt" => Self::Gt,
            "gte" => Self::Gte,
            "lt" => Self::Lt,
            "lte" => Self::Lte,
            "in" => Self::In,
            "nin" => Self::Nin,
            "contains" => Self::Contains,
            "prefix" => Self::Prefix,
            "exists" => Self::Exists,
            _ => {
                return Err(ApiError::bad_request(format!(
                    "Unknown filter operator '{s}'; use eq, ne, gt, gte, lt, lte, in, nin, contains, prefix or exists"
                )));
            }
        })
    }
}

#[derive(Debug, Clone)]
pub struct Filter {
    pub field: Field,
    pub op: FilterOp,
    pub value: Value,
}

#[derive(Debug, Clone, Default)]
pub struct ListQuery {
    pub limit: usize,
    pub cursor: Option<Cursor>,
    pub sort: Vec<(Field, bool)>, // (field, descending)
    pub filters: Vec<Filter>,
    pub fields: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Cursor {
    /// Id-ordered paging: continue after this id.
    After(String),
    /// Field-sorted or filtered paging: continue at this offset.
    Offset(usize),
}

impl Cursor {
    pub fn encode(&self) -> String {
        let v = match self {
            Cursor::After(id) => json!({ "a": id }),
            Cursor::Offset(o) => json!({ "o": o }),
        };
        URL_SAFE_NO_PAD.encode(v.to_string())
    }

    fn decode(s: &str) -> ApiResult<Self> {
        let bad = || {
            ApiError::bad_request(
                "Invalid cursor; pass meta.nextCursor from the previous page unchanged",
            )
        };
        let bytes = URL_SAFE_NO_PAD.decode(s).map_err(|_| bad())?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| bad())?;
        if let Some(a) = v["a"].as_str() {
            return Ok(Cursor::After(a.to_string()));
        }
        if let Some(o) = v["o"].as_u64() {
            return Ok(Cursor::Offset(o as usize));
        }
        Err(bad())
    }
}

fn parse_value(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

/// Parse a raw query string.
pub fn parse(raw: Option<&str>, default_limit: usize, max_limit: usize) -> ApiResult<ListQuery> {
    let mut q = ListQuery {
        limit: default_limit,
        ..Default::default()
    };
    let Some(raw) = raw else { return Ok(q) };
    if raw.len() > 8192 {
        return Err(ApiError::bad_request("Query string too long"));
    }
    for (key, value) in form_urlencoded::parse(raw.as_bytes()) {
        match key.as_ref() {
            "limit" => {
                let n: usize = value
                    .parse()
                    .map_err(|_| ApiError::bad_request("limit must be a positive integer"))?;
                if n == 0 || n > max_limit {
                    return Err(ApiError::bad_request(format!(
                        "limit must be between 1 and {max_limit}"
                    )));
                }
                q.limit = n;
            }
            "cursor" => q.cursor = Some(Cursor::decode(&value)?),
            "sort" => {
                for part in value.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                    let (desc, name) = match part.strip_prefix('-') {
                        Some(n) => (true, n),
                        None => (false, part.strip_prefix('+').unwrap_or(part)),
                    };
                    q.sort.push((Field::parse(name)?, desc));
                }
                if q.sort.len() > 5 {
                    return Err(ApiError::bad_request("At most 5 sort fields"));
                }
            }
            "fields" => {
                let fields: Vec<String> = value
                    .split(',')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(str::to_string)
                    .collect();
                q.fields = Some(fields);
            }
            k if k.starts_with("filter[") => {
                let inner = k.strip_prefix("filter[").unwrap();
                let (field, op) = match inner.split_once("][") {
                    Some((f, rest)) => (f, rest.strip_suffix(']').ok_or_else(|| bad_filter(k))?),
                    None => (inner.strip_suffix(']').ok_or_else(|| bad_filter(k))?, "eq"),
                };
                let op = FilterOp::parse(op)?;
                let value = match op {
                    FilterOp::In | FilterOp::Nin => {
                        Value::Array(value.split(',').map(|v| parse_value(v.trim())).collect())
                    }
                    FilterOp::Exists => match value.as_ref() {
                        "true" | "1" | "" => Value::Bool(true),
                        "false" | "0" => Value::Bool(false),
                        _ => return Err(ApiError::bad_request("exists takes true or false")),
                    },
                    // prefix/contains on strings compare text, so keep the raw string.
                    FilterOp::Prefix => Value::String(value.to_string()),
                    _ => parse_value(&value),
                };
                q.filters.push(Filter {
                    field: Field::parse(field)?,
                    op,
                    value,
                });
                if q.filters.len() > 20 {
                    return Err(ApiError::bad_request("At most 20 filters"));
                }
            }
            // Unknown parameters are ignored so clients can add cache-busters etc.
            _ => {}
        }
    }
    Ok(q)
}

fn bad_filter(k: &str) -> ApiError {
    ApiError::bad_request(format!(
        "Malformed filter parameter '{k}'; use filter[field] or filter[field][op]"
    ))
}

impl ListQuery {
    /// True when the page can be cut from the sorted id listing alone, without
    /// reading every record: no filters and id order.
    pub fn is_id_ordered(&self) -> bool {
        self.filters.is_empty()
            && (self.sort.is_empty() || (self.sort.len() == 1 && self.sort[0].0 == Field::Id))
    }

    pub fn id_descending(&self) -> bool {
        self.sort.first().map(|(_, d)| *d).unwrap_or(false)
    }

    pub fn matches(&self, rec: &RecordFile) -> bool {
        self.filters.iter().all(|f| filter_matches(f, rec))
    }

    pub fn compare(&self, a: &RecordFile, b: &RecordFile) -> Ordering {
        for (field, desc) in &self.sort {
            let ord = cmp_opt(field.get(a).as_deref(), field.get(b).as_deref());
            let ord = if *desc { ord.reverse() } else { ord };
            if ord != Ordering::Equal {
                return ord;
            }
        }
        a.id.cmp(&b.id)
    }

    /// Apply the `fields` projection to a record's data.
    pub fn project(&self, data: Map<String, Value>) -> Map<String, Value> {
        match &self.fields {
            None => data,
            Some(fields) => data
                .into_iter()
                .filter(|(k, _)| fields.iter().any(|f| f == k))
                .collect(),
        }
    }
}

fn filter_matches(f: &Filter, rec: &RecordFile) -> bool {
    let v = f.field.get(rec);
    let v = v.as_deref();
    match f.op {
        FilterOp::Exists => v.is_some() == f.value.as_bool().unwrap_or(true),
        FilterOp::Eq => v
            .map(|v| loose_eq(v, &f.value))
            .unwrap_or(f.value.is_null()),
        FilterOp::Ne => !v
            .map(|v| loose_eq(v, &f.value))
            .unwrap_or(f.value.is_null()),
        FilterOp::Gt => v.is_some_and(|v| comparable(v, &f.value) == Some(Ordering::Greater)),
        FilterOp::Gte => v.is_some_and(|v| {
            matches!(
                comparable(v, &f.value),
                Some(Ordering::Greater | Ordering::Equal)
            )
        }),
        FilterOp::Lt => v.is_some_and(|v| comparable(v, &f.value) == Some(Ordering::Less)),
        FilterOp::Lte => v.is_some_and(|v| {
            matches!(
                comparable(v, &f.value),
                Some(Ordering::Less | Ordering::Equal)
            )
        }),
        FilterOp::In => v.is_some_and(|v| {
            f.value
                .as_array()
                .is_some_and(|opts| opts.iter().any(|o| loose_eq(v, o)))
        }),
        FilterOp::Nin => !v.is_some_and(|v| {
            f.value
                .as_array()
                .is_some_and(|opts| opts.iter().any(|o| loose_eq(v, o)))
        }),
        FilterOp::Contains => match v {
            Some(Value::String(s)) => s.contains(&value_as_text(&f.value)),
            Some(Value::Array(a)) => a.iter().any(|x| loose_eq(x, &f.value)),
            _ => false,
        },
        FilterOp::Prefix => match v {
            Some(Value::String(s)) => s.starts_with(&value_as_text(&f.value)),
            _ => false,
        },
    }
}

fn value_as_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Equality that treats `5` and `5.0` as equal, and a string query value as equal
/// to the same text stored as a string.
fn loose_eq(stored: &Value, query: &Value) -> bool {
    match (stored, query) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::String(a), b) if !b.is_string() => *a == value_as_text(b),
        (a, b) => a == b,
    }
}

fn comparable(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64()?.partial_cmp(&y.as_f64()?),
        (Value::String(x), y) => Some(x.as_str().cmp(value_as_text(y).as_str())),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

/// Total order for sorting: missing < null < booleans < numbers < strings < arrays < objects.
fn cmp_opt(a: Option<&Value>, b: Option<&Value>) -> Ordering {
    fn rank(v: Option<&Value>) -> u8 {
        match v {
            None => 0,
            Some(Value::Null) => 1,
            Some(Value::Bool(_)) => 2,
            Some(Value::Number(_)) => 3,
            Some(Value::String(_)) => 4,
            Some(Value::Array(_)) => 5,
            Some(Value::Object(_)) => 6,
        }
    }
    match (a, b) {
        (Some(Value::Bool(x)), Some(Value::Bool(y))) => x.cmp(y),
        (Some(Value::Number(x)), Some(Value::Number(y))) => x
            .as_f64()
            .unwrap_or(0.0)
            .partial_cmp(&y.as_f64().unwrap_or(0.0))
            .unwrap_or(Ordering::Equal),
        (Some(Value::String(x)), Some(Value::String(y))) => x.cmp(y),
        (Some(x @ Value::Array(_)), Some(y @ Value::Array(_)))
        | (Some(x @ Value::Object(_)), Some(y @ Value::Object(_))) => {
            x.to_string().cmp(&y.to_string())
        }
        _ => rank(a).cmp(&rank(b)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(id: &str, data: Value) -> RecordFile {
        RecordFile {
            write_id: None,
            id: id.into(),
            version: 1,
            created_at: format!("2026-01-01T00:00:0{}Z", id.len() % 10),
            updated_at: "2026-01-01T00:00:00Z".into(),
            data: data.as_object().unwrap().clone(),
        }
    }

    fn q(s: &str) -> ListQuery {
        parse(Some(s), 50, 1000).unwrap()
    }

    #[test]
    fn parses_everything() {
        let q = q(
            "limit=10&sort=-age,_id&filter[status]=active&filter[age][gte]=18&filter[tags][in]=a,b&fields=name,age",
        );
        assert_eq!(q.limit, 10);
        assert_eq!(
            q.sort,
            vec![(Field::Data(vec!["age".into()]), true), (Field::Id, false)]
        );
        assert_eq!(q.filters.len(), 3);
        assert_eq!(q.filters[1].op, FilterOp::Gte);
        assert_eq!(q.filters[1].value, json!(18));
        assert_eq!(q.filters[2].value, json!(["a", "b"]));
        assert_eq!(q.fields, Some(vec!["name".to_string(), "age".to_string()]));
        assert!(!q.is_id_ordered());
    }

    #[test]
    fn rejects_bad_input() {
        for bad in [
            "limit=0",
            "limit=5000",
            "limit=x",
            "filter[a][near]=1",
            "filter[a=1",
            "sort=_secret",
            "cursor=!!",
            "filter[a..b]=1",
        ] {
            assert!(parse(Some(bad), 50, 1000).is_err(), "{bad}");
        }
    }

    #[test]
    fn filters() {
        let r = rec(
            "a",
            json!({"status": "active", "age": 30, "tags": ["x", "y"], "addr": {"city": "Paris"}, "name": "Ada"}),
        );
        assert!(q("filter[status]=active").matches(&r));
        assert!(!q("filter[status]=gone").matches(&r));
        assert!(q("filter[age][gt]=18&filter[age][lte]=30").matches(&r));
        assert!(!q("filter[age][lt]=30").matches(&r));
        assert!(q("filter[age]=30.0").matches(&r));
        assert!(q("filter[tags][contains]=x").matches(&r));
        assert!(q("filter[addr.city]=Paris").matches(&r));
        assert!(q("filter[name][prefix]=Ad").matches(&r));
        assert!(q("filter[status][in]=active,pending").matches(&r));
        assert!(q("filter[status][nin]=gone").matches(&r));
        assert!(q("filter[missing][exists]=false").matches(&r));
        assert!(q("filter[missing]=null").matches(&r));
        assert!(q("filter[status][ne]=gone").matches(&r));
        assert!(q("filter[_id]=a").matches(&r));
    }

    #[test]
    fn sorting_is_total_and_stable() {
        let a = rec("a", json!({"n": 2}));
        let b = rec("b", json!({"n": 1}));
        let c = rec("c", json!({}));
        let mut v = [a.clone(), b.clone(), c.clone()];
        let query = q("sort=n");
        v.sort_by(|x, y| query.compare(x, y));
        assert_eq!(
            v.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["c", "b", "a"]
        );
        let query = q("sort=-n");
        v.sort_by(|x, y| query.compare(x, y));
        assert_eq!(
            v.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
    }

    #[test]
    fn cursor_roundtrip() {
        for c in [Cursor::After("01abc".into()), Cursor::Offset(150)] {
            assert_eq!(Cursor::decode(&c.encode()).unwrap(), c);
        }
    }
}
