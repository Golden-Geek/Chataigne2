use base64::{engine::general_purpose::STANDARD, Engine};
use golden_core::parameter::{ParamValue, RangeConstraint};
use rosc::{OscArray, OscColor, OscMessage, OscMidiMessage, OscTime, OscType};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

pub(super) const MAX_PATH: usize = 2048;
pub(super) const MAX_VALUE: usize = 64 * 1024;
const MAX_NODES: usize = 50_000;
const MAX_ARGUMENTS: usize = 64;

#[derive(Deserialize)]
#[serde(rename_all = "UPPERCASE")]
struct Description {
    full_path: Option<String>,
    #[serde(default)]
    description: String,
    contents: Option<BTreeMap<String, Description>>,
    #[serde(rename = "TYPE")]
    tags: Option<String>,
    access: Option<u8>,
    #[serde(default)]
    value: Value,
    #[serde(default)]
    range: Value,
}

#[derive(PartialEq)]
pub(super) struct Address {
    pub path: String,
    pub description: String,
    pub is_container: bool,
    pub children: BTreeMap<String, Address>,
    pub method: Option<Method>,
}

#[derive(PartialEq)]
pub(super) struct Method {
    pub args: Vec<Argument>,
    shape: Vec<Shape>,
    pub readable: bool,
    pub writable: bool,
    symbol_tags: u64,
}

#[derive(Debug)]
pub(super) struct Outgoing {
    pub message: OscMessage,
    pub symbol_tags: u64,
}

#[derive(PartialEq)]
pub(super) struct Argument {
    pub tag: char,
    pub initial: Option<ParamValue>,
    pub range: Option<RangeConstraint>,
}

#[derive(PartialEq)]
enum Shape {
    Atom(usize),
    Array(Vec<Shape>),
}

impl Address {
    pub fn parse(bytes: &[u8], supports_value: bool) -> Result<Self, String> {
        let root: Description = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
        if root.full_path.is_none() && root.contents.is_none() && root.tags.is_none() {
            return Err("OSCQuery response does not describe an address space".into());
        }
        let path = root.namespace_path()?.to_owned();
        let depth = if path == "/" { 0 } else { path.matches('/').count() };
        let mut budget = MAX_NODES - depth;
        let mut address = root.prepare(path, supports_value, &mut budget, depth)?;
        // Keep the advertised prefix in the tree so OSC writes and LISTEN use the wire address.
        while address.path != "/" {
            let (parent, name) = address.path.rsplit_once('/').expect("validated OSC path");
            let parent = if parent.is_empty() { "/" } else { parent };
            address = Self {
                path: parent.into(),
                description: String::new(),
                is_container: true,
                method: None,
                children: BTreeMap::from([(name.into(), address)]),
            };
        }
        Ok(address)
    }

    pub fn weight(&self) -> usize {
        256 + self.path.capacity()
            + self.description.capacity()
            + self.method.as_ref().map_or(0, |method| {
                method
                    .args
                    .iter()
                    .map(|arg| 128 + arg.initial.as_ref().map_or(0, value_weight))
                    .sum()
            })
            + self
                .children
                .iter()
                .map(|(name, child)| 64 + name.capacity() + child.weight())
                .sum::<usize>()
    }

    pub fn same_layout(&self, other: &Self) -> bool {
        self.path == other.path
            && self.description == other.description
            && self.is_container == other.is_container
            && match (&self.method, &other.method) {
                (Some(left), Some(right)) => left.same_layout(right),
                (None, None) => true,
                _ => false,
            }
            && self.children.len() == other.children.len()
            && self
                .children
                .values()
                .zip(other.children.values())
                .all(|(left, right)| left.same_layout(right))
    }
}

impl Description {
    fn declared_path(&self) -> Option<&str> {
        self.full_path.as_deref().filter(|path| !path.trim().is_empty())
    }

    fn namespace_path(&self) -> Result<&str, String> {
        let path = self.declared_path().unwrap_or_default().trim_end_matches('/');
        if path.is_empty() {
            return Ok("/");
        }
        // Some servers put their name on the top-level container while publishing
        // the actual methods directly under the OSC root.
        if self.tags.is_none()
            && self.contents.is_some()
            && (!valid_path(path) || self.first_declared_child_matches("/") == Some(true))
        {
            return Ok("/");
        }
        if valid_path(path) {
            return Ok(path);
        }
        Err("OSCQuery response has an invalid namespace address".into())
    }

    fn first_declared_child_matches(&self, parent: &str) -> Option<bool> {
        for (name, child) in self.contents.as_ref()? {
            let expected = child_path(parent, name);
            if let Some(path) = child.declared_path() {
                return Some(path == expected);
            }
            if let Some(matches) = child.first_declared_child_matches(&expected) {
                return Some(matches);
            }
        }
        None
    }

    fn prepare(self, path: String, supports_value: bool, budget: &mut usize, depth: usize) -> Result<Address, String> {
        if *budget == 0 || depth > 48 || !valid_path(&path) {
            return Err("OSCQuery namespace exceeds the supported size, depth, or address limit".into());
        }
        *budget -= 1;
        let mut children = BTreeMap::new();
        let is_container = self.contents.is_some() || self.tags.is_none();
        for (name, child) in self.contents.unwrap_or_default() {
            let expected = child_path(&path, &name);
            if name.contains('/') {
                return Err(format!("OSCQuery child name contains a path separator: {name}"));
            }
            if let Some(declared) = child.declared_path().filter(|declared| *declared != expected) {
                return Err(format!(
                    "OSCQuery address {declared} does not match its position at {expected}"
                ));
            }
            children.insert(name, child.prepare(expected, supports_value, budget, depth + 1)?);
        }
        let method = self.tags.as_deref().and_then(|tags| {
            let access = self
                .access
                .unwrap_or(2 | u8::from(supports_value || !self.value.is_null()));
            parse_method(tags, access, &self.value, &self.range)
        });
        Ok(Address {
            path,
            description: self.description,
            is_container,
            children,
            method,
        })
    }
}

pub(super) fn valid_path(path: &str) -> bool {
    path.len() <= MAX_PATH
        && (path == "/"
            || path.strip_prefix('/').is_some_and(|tail| {
                tail.split('/').all(|segment| {
                    !matches!(segment, "" | "." | "..")
                        && !segment
                            .chars()
                            .any(|c| c.is_control() || matches!(c, ' ' | '#' | '*' | ',' | '?' | '[' | ']' | '{' | '}'))
                })
            }))
}

fn child_path(parent: &str, name: &str) -> String {
    format!("{}/{name}", parent.trim_end_matches('/'))
}

fn parse_method(tags: &str, access: u8, values: &Value, ranges: &Value) -> Option<Method> {
    let tags = tags.strip_prefix(',').unwrap_or(tags);
    if tags.len() > MAX_ARGUMENTS {
        return None;
    }
    let symbol_tags = tags
        .bytes()
        .enumerate()
        .fold(0, |mask, (index, tag)| mask | if tag == b'S' { 1 << index } else { 0 });
    let mut args = Vec::new();
    let mut tags = tags.chars().peekable();
    let shape = parse_shape(&mut tags, values, ranges, &mut args, false)?;
    Some(Method {
        args,
        shape,
        readable: access & 1 != 0,
        writable: access & 2 != 0,
        symbol_tags,
    })
}

fn parse_shape(
    tags: &mut std::iter::Peekable<std::str::Chars<'_>>,
    values: &Value,
    ranges: &Value,
    args: &mut Vec<Argument>,
    nested: bool,
) -> Option<Vec<Shape>> {
    let mut shape = Vec::new();
    while let Some(tag) = tags.next() {
        let index = shape.len();
        let value = item(values, index);
        let range = item(ranges, index);
        match tag {
            ']' => return nested.then_some(shape),
            '[' => shape.push(Shape::Array(parse_shape(
                tags,
                value.unwrap_or(&Value::Null),
                range.unwrap_or(&Value::Null),
                args,
                true,
            )?)),
            tag if "ifdhsScrTFbmtNI".contains(tag) => {
                let tag = if tag == 'F' { 'T' } else { tag };
                shape.push(Shape::Atom(args.len()));
                args.push(Argument {
                    tag,
                    initial: value.and_then(|value| json_value(tag, value)),
                    range: range.and_then(|range| numeric_range(tag, range)),
                });
            }
            _ => return None,
        }
    }
    (!nested).then_some(shape)
}

fn item(attribute: &Value, index: usize) -> Option<&Value> {
    match attribute {
        Value::Array(values) => values.get(index),
        Value::Null => None,
        shared => Some(shared),
    }
}

fn numeric_range(tag: char, range: &Value) -> Option<RangeConstraint> {
    if !matches!(tag, 'i' | 'f' | 'd') {
        return None;
    }
    let min = range.get("MIN").and_then(Value::as_f64);
    let max = range.get("MAX").and_then(Value::as_f64);
    if (min.is_none() && max.is_none()) || matches!((min, max), (Some(min), Some(max)) if min > max) {
        return None;
    }
    Some(RangeConstraint::Uniform { min, max })
}

impl Argument {
    pub fn default_value(&self) -> ParamValue {
        match self.tag {
            'i' => ParamValue::Int(0),
            'f' | 'd' => ParamValue::Float(0.0),
            'T' => ParamValue::Bool(false),
            'r' => ParamValue::Color(0.0, 0.0, 0.0, 1.0),
            'b' => ParamValue::Bytes(Vec::new()),
            'm' => ParamValue::Bytes(vec![0; 4]),
            'h' | 't' => ParamValue::Str("0".into()),
            'c' => ParamValue::Str(" ".into()),
            'N' | 'I' => ParamValue::Trigger(),
            _ => ParamValue::Str(String::new()),
        }
    }
}

impl Method {
    fn same_layout(&self, other: &Self) -> bool {
        self.readable == other.readable
            && self.writable == other.writable
            && self.shape == other.shape
            && self.args.len() == other.args.len()
            && self
                .args
                .iter()
                .zip(&other.args)
                .all(|(left, right)| left.tag == right.tag && left.range == right.range)
    }

    pub fn message(&self, path: &str, values: &[ParamValue]) -> Option<Outgoing> {
        Some(Outgoing {
            message: OscMessage {
                addr: path.into(),
                args: self.encode(values)?,
            },
            symbol_tags: self.symbol_tags,
        })
    }

    pub fn encode(&self, values: &[ParamValue]) -> Option<Vec<OscType>> {
        encode_shape(&self.shape, &self.args, values)
    }

    pub fn decode(&self, values: &[OscType]) -> Option<Vec<ParamValue>> {
        let mut output = Vec::with_capacity(self.args.len());
        decode_shape(&self.shape, &self.args, values, &mut output)?;
        Some(output)
    }

    pub fn is_trigger(&self) -> bool {
        self.args.is_empty() || self.args.iter().any(|arg| matches!(arg.tag, 'N' | 'I'))
    }
}

fn encode_shape(shape: &[Shape], args: &[Argument], values: &[ParamValue]) -> Option<Vec<OscType>> {
    shape
        .iter()
        .map(|part| match part {
            Shape::Atom(index) => encode_value(args[*index].tag, values.get(*index)?),
            Shape::Array(parts) => Some(OscType::Array(OscArray {
                content: encode_shape(parts, args, values)?,
            })),
        })
        .collect()
}

fn decode_shape(shape: &[Shape], args: &[Argument], values: &[OscType], output: &mut Vec<ParamValue>) -> Option<()> {
    if shape.len() != values.len() {
        return None;
    }
    for (part, value) in shape.iter().zip(values) {
        match (part, value) {
            (Shape::Atom(index), value) => output.push(decode_value(args[*index].tag, value)?),
            (Shape::Array(shape), OscType::Array(array)) => decode_shape(shape, args, &array.content, output)?,
            _ => return None,
        }
    }
    Some(())
}

fn color(r: u8, g: u8, b: u8, a: u8) -> ParamValue {
    let channel = |byte: u8| f64::from(byte) / 255.0;
    ParamValue::Color(channel(r), channel(g), channel(b), channel(a))
}

fn json_value(tag: char, value: &Value) -> Option<ParamValue> {
    Some(match tag {
        'i' => ParamValue::Int(value.as_i64()?.try_into().ok()?),
        'f' | 'd' => ParamValue::Float(value.as_f64()?),
        'h' => ParamValue::Str(value.as_i64()?.to_string()),
        't' => ParamValue::Str(value.as_u64()?.to_string()),
        's' | 'S' | 'c' => ParamValue::Str(value.as_str()?.to_owned()),
        'T' => ParamValue::Bool(value.as_bool()?),
        'b' | 'm' => ParamValue::Bytes(STANDARD.decode(value.as_str()?).ok()?),
        'r' => {
            let hex = value.as_str()?.strip_prefix('#')?;
            if hex.len() != 8 {
                return None;
            }
            let [r, g, b, a] = u32::from_str_radix(hex, 16).ok()?.to_be_bytes();
            color(r, g, b, a)
        }
        _ => return None,
    })
    .filter(|value| value_weight(value) <= MAX_VALUE)
}

fn decode_value(tag: char, value: &OscType) -> Option<ParamValue> {
    Some(match (tag, value) {
        ('i', OscType::Int(value)) => ParamValue::Int(*value),
        ('f', OscType::Float(value)) if value.is_finite() => ParamValue::Float(f64::from(*value)),
        ('d', OscType::Double(value)) if value.is_finite() => ParamValue::Float(*value),
        ('h', OscType::Long(value)) => ParamValue::Str(value.to_string()),
        ('t', OscType::Time(value)) => {
            ParamValue::Str(((u64::from(value.seconds) << 32) | u64::from(value.fractional)).to_string())
        }
        ('s' | 'S', OscType::String(value)) => ParamValue::Str(value.clone()),
        ('c', OscType::Char(value)) => ParamValue::Str(value.to_string()),
        ('T', OscType::Bool(value)) => ParamValue::Bool(*value),
        ('r', OscType::Color(value)) => color(value.red, value.green, value.blue, value.alpha),
        ('b', OscType::Blob(value)) => ParamValue::Bytes(value.clone()),
        ('m', OscType::Midi(value)) => ParamValue::Bytes(vec![value.port, value.status, value.data1, value.data2]),
        ('N', OscType::Nil) | ('I', OscType::Inf) => ParamValue::Trigger(),
        _ => return None,
    })
    .filter(|value| value_weight(value) <= MAX_VALUE)
}

fn encode_value(tag: char, value: &ParamValue) -> Option<OscType> {
    if value_weight(value) > MAX_VALUE {
        return None;
    }
    Some(match (tag, value) {
        ('i', ParamValue::Int(value)) => OscType::Int(*value),
        ('f', ParamValue::Float(value)) if (*value as f32).is_finite() => OscType::Float(*value as f32),
        ('d', ParamValue::Float(value)) if value.is_finite() => OscType::Double(*value),
        ('h', ParamValue::Str(value)) => OscType::Long(value.parse().ok()?),
        ('t', ParamValue::Str(value)) => {
            let value: u64 = value.parse().ok()?;
            OscType::Time(OscTime {
                seconds: (value >> 32) as u32,
                fractional: value as u32,
            })
        }
        ('s' | 'S', ParamValue::Str(value)) if !value.contains('\0') => OscType::String(value.clone()),
        ('c', ParamValue::Str(value)) if value.chars().count() == 1 => OscType::Char(value.chars().next()?),
        ('T', ParamValue::Bool(value)) => OscType::Bool(*value),
        ('r', ParamValue::Color(r, g, b, a)) => {
            let channel = |value: &f64| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
            OscType::Color(OscColor {
                red: channel(r),
                green: channel(g),
                blue: channel(b),
                alpha: channel(a),
            })
        }
        ('b', ParamValue::Bytes(value)) => OscType::Blob(value.clone()),
        ('m', ParamValue::Bytes(value)) => {
            let [port, status, data1, data2] = value.as_slice() else {
                return None;
            };
            OscType::Midi(OscMidiMessage {
                port: *port,
                status: *status,
                data1: *data1,
                data2: *data2,
            })
        }
        ('N', ParamValue::Trigger()) => OscType::Nil,
        ('I', ParamValue::Trigger()) => OscType::Inf,
        _ => return None,
    })
}

pub(super) fn value_weight(value: &ParamValue) -> usize {
    match value {
        ParamValue::Str(text) => text.len(),
        ParamValue::Bytes(bytes) => bytes.len(),
        _ => 0,
    }
}

pub(super) fn message_weight(message: &OscMessage) -> usize {
    fn arg_weight(arg: &OscType) -> usize {
        64 + match arg {
            OscType::String(value) => value.capacity(),
            OscType::Blob(value) => value.capacity(),
            OscType::Array(value) => value.content.iter().map(arg_weight).sum(),
            _ => 0,
        }
    }
    128 + message.addr.capacity() + message.args.iter().map(arg_weight).sum::<usize>()
}
