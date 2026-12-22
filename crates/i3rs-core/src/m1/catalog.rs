//! Bounded metadata extraction from the TuneConfig XML embedded in M1 logs.
//!
//! Channel words are identified by their address base and offset. Explicit
//! DefaultLocale units use the bounded affine conversions verified against a
//! Tune-produced recording. Unknown pairs retain physical units with a warning.
//! A2L calibration tables are not needed for this catalog.

use std::collections::BTreeMap;
use std::sync::Arc;

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

pub(super) const MAX_XML_BYTES: usize = 16 * 1024 * 1024;
const MAX_NODES: usize = 1_000_000;
const MAX_DEPTH: usize = 128;
const MAX_ATTRIBUTE_BYTES: usize = 16 * 1024;
const MAX_TEXT_NODE_BYTES: usize = 1024 * 1024;
const MAX_OWNED_TEXT_BYTES: usize = 32 * 1024 * 1024;
const MAX_LABEL_COPIES: usize = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValueType {
    F32,
    U32,
    I32,
    I32E7,
    Enum,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChannelDefinition {
    pub name: String,
    pub unit: String,
    pub data_type: ValueType,
    pub enum_labels: Arc<BTreeMap<i32, String>>,
    pub display_decimals: u8,
    pub display_scale: f64,
    pub display_offset: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Catalog {
    pub channels: BTreeMap<(u32, u32), ChannelDefinition>,
    /// Logging event index to rate in Hz. Firmware update schedules on an item
    /// are distinct from the selected logging packet's event index.
    pub events: BTreeMap<u32, f64>,
    /// No clock field in TuneConfig has been established. The decoder must use
    /// its independently established board-clock/fallback contract.
    pub sys_clock_hz: Option<f64>,
    /// Unknown requested locale conversions, keyed by scalar address. Callers
    /// should surface warnings only for channels actually selected by setups.
    pub unit_conversion_warnings: BTreeMap<(u32, u32), String>,
}

/// Parse a single TuneConfig document without DTDs or external entities.
/// `max_items` bounds retained channel definitions, enum tables/labels and
/// events together. Separate hard byte, XML-node, depth and label-copy budgets
/// also apply. Addressed scalar types outside the supported set are errors.
pub fn parse_catalog(xml: &[u8], max_items: usize) -> Result<Catalog, String> {
    if xml.len() > MAX_XML_BYTES {
        return Err(format!(
            "TuneConfig exceeds the {MAX_XML_BYTES}-byte XML limit"
        ));
    }
    if max_items == 0 {
        return Err("TuneConfig item budget must be nonzero".into());
    }
    let mut reader = Reader::from_reader(xml);
    let mut parser = Parser::new(max_items);
    loop {
        match reader
            .read_event()
            .map_err(|error| format!("Invalid TuneConfig XML: {error}"))?
        {
            Event::Start(element) => {
                let raw_name = element.name();
                let name = validate_name(raw_name.as_ref())?;
                parser.start(name, &element, &reader)?;
            }
            Event::Empty(element) => {
                let raw_name = element.name();
                let name = validate_name(raw_name.as_ref())?;
                parser.start(name, &element, &reader)?;
                parser.end(name.as_bytes())?;
            }
            Event::End(element) => {
                let raw_name = element.name();
                let name = validate_name(raw_name.as_ref())?;
                parser.end(name.as_bytes())?;
            }
            Event::DocType(_) => {
                return Err("TuneConfig DTDs and external entities are unsupported".into());
            }
            Event::Decl(declaration) => {
                if parser.root_seen
                    || declaration
                        .version()
                        .map_err(|error| format!("Invalid XML declaration: {error}"))?
                        .as_ref()
                        != b"1.0"
                {
                    return Err("Expected an XML 1.0 declaration before TuneConfig".into());
                }
                if let Some(encoding) = declaration.encoding()
                    && !encoding
                        .map_err(|error| format!("Invalid XML encoding: {error}"))?
                        .eq_ignore_ascii_case(b"utf-8")
                {
                    return Err("TuneConfig must use UTF-8 XML encoding".into());
                }
            }
            Event::Text(text) => {
                if text.len() > MAX_TEXT_NODE_BYTES {
                    return Err("TuneConfig text node exceeds its byte limit".into());
                }
                let text = text
                    .decode()
                    .map_err(|error| format!("Invalid TuneConfig text: {error}"))?;
                if parser.tags.is_empty() && !text.trim().is_empty() {
                    return Err("Unexpected text outside TuneConfig root".into());
                }
            }
            Event::CData(text) => {
                if text.len() > MAX_TEXT_NODE_BYTES || parser.tags.is_empty() {
                    return Err("Invalid or oversized TuneConfig CDATA".into());
                }
                text.decode()
                    .map_err(|error| format!("Invalid TuneConfig CDATA: {error}"))?;
            }
            Event::GeneralRef(reference) => {
                if parser.tags.is_empty() {
                    return Err("Unexpected entity reference outside TuneConfig root".into());
                }
                let name = reference
                    .decode()
                    .map_err(|error| format!("Invalid XML reference: {error}"))?;
                let character = reference
                    .resolve_char_ref()
                    .map_err(|error| format!("Invalid XML character reference: {error}"))?;
                if !matches!(name.as_ref(), "amp" | "lt" | "gt" | "apos" | "quot")
                    && character.is_none()
                {
                    return Err("Custom TuneConfig entity references are unsupported".into());
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    parser.finish()
}

fn validate_name(bytes: &[u8]) -> Result<&str, String> {
    if bytes.len() > 256 {
        return Err("TuneConfig element name is too long".into());
    }
    std::str::from_utf8(bytes).map_err(|error| format!("Invalid XML element name: {error}"))
}

fn scan_attributes<F>(
    element: &BytesStart<'_>,
    reader: &Reader<&[u8]>,
    mut on_attr: F,
) -> Result<(), String>
where
    F: FnMut(&str, &str) -> Result<(), String>,
{
    for (count, attribute) in element.attributes().enumerate() {
        if count >= 64 {
            return Err("Too many attributes on a TuneConfig element".into());
        }
        let attribute =
            attribute.map_err(|error| format!("Invalid TuneConfig attribute: {error}"))?;
        if attribute.value.len() > MAX_ATTRIBUTE_BYTES {
            return Err("TuneConfig attribute exceeds its byte limit".into());
        }
        let key = validate_name(attribute.key.as_ref())?;
        let value = attribute
            .decoded_and_normalized_value(quick_xml::XmlVersion::Implicit1_0, reader.decoder())
            .map_err(|error| format!("Invalid TuneConfig attribute value: {error}"))?;
        on_attr(key, value.as_ref())?;
    }
    Ok(())
}

fn require_attr(value: Option<String>, key: &str) -> Result<String, String> {
    value
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("TuneConfig element is missing {key}"))
}

fn number(text: &str) -> Result<u32, String> {
    let value = if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16)
    } else {
        text.parse()
    };
    value.map_err(|_| format!("Invalid TuneConfig unsigned integer: {text}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagKind {
    TuneConfig,
    System,
    TargetModel,
    Events,
    Event,
    EnumTable,
    Enum,
    EnumItem,
    Properties,
    Value,
    Address,
    DefaultLocale,
    BuiltIn,
    Other,
}

impl TagKind {
    fn from_name(name: &str) -> Self {
        match name {
            "TuneConfig" => Self::TuneConfig,
            "System" => Self::System,
            "TargetModel" => Self::TargetModel,
            "Events" => Self::Events,
            "Event" => Self::Event,
            "EnumTable" => Self::EnumTable,
            "Enum" => Self::Enum,
            "EnumItem" => Self::EnumItem,
            "Properties" => Self::Properties,
            "Value" => Self::Value,
            "Address" => Self::Address,
            "DefaultLocale" => Self::DefaultLocale,
            _ if name.starts_with("BuiltIn.") => Self::BuiltIn,
            _ => Self::Other,
        }
    }
}

struct TagEntry {
    start: usize,
    len: usize,
    kind: TagKind,
}

struct Value {
    depth: usize,
    kind: Option<String>,
    unit: String,
    enum_id: Option<u32>,
}

struct Item {
    depth: usize,
    is_io_resource_param: bool,
    path: String,
    output: Option<String>,
    properties_depth: Option<usize>,
    value: Option<Value>,
    address: Option<(u32, u32)>,
    default_locale_seen: bool,
    decimals: Option<u8>,
    display_unit: Option<String>,
}

struct PendingChannel {
    definition: ChannelDefinition,
    enum_id: Option<u32>,
}

struct EnumTable {
    depth: usize,
    id: u32,
    labels: BTreeMap<i32, String>,
}

struct Parser {
    tag_bytes: Vec<u8>,
    tags: Vec<TagEntry>,
    items: Vec<Item>,
    current_enum: Option<EnumTable>,
    enums: BTreeMap<u32, Arc<BTreeMap<i32, String>>>,
    channels: BTreeMap<(u32, u32), PendingChannel>,
    events: BTreeMap<u32, f64>,
    unit_conversion_warnings: BTreeMap<(u32, u32), String>,
    remaining_items: usize,
    nodes: usize,
    owned_text: usize,
    root_seen: bool,
    root_closed: bool,
}

impl Parser {
    fn new(max_items: usize) -> Self {
        Self {
            tag_bytes: Vec::with_capacity(1024),
            tags: Vec::with_capacity(32),
            items: Vec::with_capacity(16),
            current_enum: None,
            enums: BTreeMap::new(),
            channels: BTreeMap::new(),
            events: BTreeMap::new(),
            unit_conversion_warnings: BTreeMap::new(),
            remaining_items: max_items,
            nodes: 0,
            owned_text: 0,
            root_seen: false,
            root_closed: false,
        }
    }

    fn consume_item(&mut self) -> Result<(), String> {
        self.remaining_items = self
            .remaining_items
            .checked_sub(1)
            .ok_or("TuneConfig retained-item budget exceeded")?;
        Ok(())
    }

    fn text_budget(&mut self, bytes: usize) -> Result<(), String> {
        self.owned_text = self
            .owned_text
            .checked_add(bytes)
            .filter(|total| *total <= MAX_OWNED_TEXT_BYTES)
            .ok_or("TuneConfig owned text budget exceeded")?;
        Ok(())
    }

    fn start(
        &mut self,
        name: &str,
        element: &BytesStart<'_>,
        reader: &Reader<&[u8]>,
    ) -> Result<(), String> {
        self.nodes += 1;
        if self.nodes > MAX_NODES || self.tags.len() >= MAX_DEPTH {
            return Err("TuneConfig XML node/depth budget exceeded".into());
        }
        let kind = TagKind::from_name(name);
        if self.tags.is_empty() {
            if self.root_seen || kind != TagKind::TuneConfig {
                return Err("Expected one TuneConfig XML root".into());
            }
            self.root_seen = true;
        }
        let start = self.tag_bytes.len();
        self.tag_bytes.extend_from_slice(name.as_bytes());
        self.tags.push(TagEntry {
            start,
            len: name.len(),
            kind,
        });
        let depth = self.tags.len();
        let parent_kind = depth.checked_sub(2).map(|index| self.tags[index].kind);

        if kind == TagKind::BuiltIn {
            let mut item_name: Option<String> = None;
            scan_attributes(element, reader, |key, value| {
                if key == "Name" {
                    item_name = Some(value.to_owned());
                }
                Ok(())
            })?;
            let segment = require_attr(item_name, "Name")?;
            let path = match self.items.last() {
                Some(parent) => format!("{}.{}", parent.path, segment),
                None => segment,
            };
            if path.len() > MAX_ATTRIBUTE_BYTES {
                return Err("TuneConfig item path is too long".into());
            }
            self.items.push(Item {
                depth,
                is_io_resource_param: name == "BuiltIn.IOResourceParameter",
                path,
                output: None,
                properties_depth: None,
                value: None,
                address: None,
                default_locale_seen: false,
                decimals: None,
                display_unit: None,
            });
            return Ok(());
        }

        if depth == 2 && kind == TagKind::EnumTable {
            let mut bad_namespace = false;
            scan_attributes(element, reader, |key, value| {
                if key == "Namespace" && value != "_DataType" {
                    bad_namespace = true;
                }
                Ok(())
            })?;
            if bad_namespace {
                return Err("Unsupported TuneConfig enum namespace".into());
            }
            return Ok(());
        }

        if self.path_is(&[TagKind::TuneConfig, TagKind::EnumTable, TagKind::Enum]) {
            self.consume_item()?;
            let mut id_text: Option<String> = None;
            scan_attributes(element, reader, |key, value| {
                if key == "ID" {
                    id_text = Some(value.to_owned());
                }
                Ok(())
            })?;
            let id = number(&require_attr(id_text, "ID")?)?;
            self.current_enum = Some(EnumTable {
                depth,
                id,
                labels: BTreeMap::new(),
            });
            return Ok(());
        }

        if let Some(table) = &self.current_enum
            && depth == table.depth + 1
            && kind == TagKind::EnumItem
        {
            self.consume_item()?;
            let mut name_attr: Option<String> = None;
            let mut value_attr: Option<String> = None;
            scan_attributes(element, reader, |key, value| {
                match key {
                    "Name" => name_attr = Some(value.to_owned()),
                    "Value" => value_attr = Some(value.to_owned()),
                    _ => {}
                }
                Ok(())
            })?;
            let label = require_attr(name_attr, "Name")?.trim().to_owned();
            if label.is_empty() {
                return Err("TuneConfig enum item name cannot be blank".into());
            }
            self.text_budget(label.len())?;
            let value = require_attr(value_attr, "Value")?
                .parse::<i32>()
                .map_err(|_| "Invalid TuneConfig signed enum value")?;
            if self
                .current_enum
                .as_mut()
                .unwrap()
                .labels
                .insert(value, label)
                .is_some()
            {
                return Err("Duplicate TuneConfig enum value".into());
            }
            return Ok(());
        }

        if self.path_is(&[
            TagKind::TuneConfig,
            TagKind::System,
            TagKind::TargetModel,
            TagKind::Events,
            TagKind::Event,
        ]) {
            self.consume_item()?;
            let mut index_attr: Option<String> = None;
            let mut period_attr: Option<String> = None;
            scan_attributes(element, reader, |key, value| {
                match key {
                    "Index" => index_attr = Some(value.to_owned()),
                    "Period" => period_attr = Some(value.to_owned()),
                    _ => {}
                }
                Ok(())
            })?;
            let index = number(&require_attr(index_attr, "Index")?)?;
            let period: f64 = require_attr(period_attr, "Period")?
                .parse()
                .map_err(|_| "Invalid TuneConfig event period")?;
            let raw_rate = period.recip();
            if !period.is_finite() || period <= 0. || !raw_rate.is_finite() || raw_rate <= 0. {
                return Err("TuneConfig event period/rate must be finite and positive".into());
            }
            // Snap decimal-rounded reciprocals (e.g. 0.014705882 -> 68 Hz,
            // 1/49 -> 49 Hz) to their exact integer rate when within 1 ppm.
            let rounded = raw_rate.round();
            let rate = if (1. ..=65_535.).contains(&rounded)
                && (raw_rate - rounded).abs() <= rounded * 1e-6
            {
                rounded
            } else {
                raw_rate
            };
            if self.events.insert(index, rate).is_some() {
                return Err("Duplicate TuneConfig event index".into());
            }
            return Ok(());
        }

        if let Some(item) = self.items.last_mut() {
            match kind {
                TagKind::Properties if depth == item.depth + 1 => {
                    let mut output = None;
                    scan_attributes(element, reader, |key, value| {
                        if key == "ItemValue" {
                            output = Some(value.to_owned());
                        }
                        Ok(())
                    })?;
                    if item.properties_depth.replace(depth).is_some() {
                        return Err("Duplicate direct TuneConfig Properties".into());
                    }
                    item.output = output;
                    return Ok(());
                }
                TagKind::Value
                    if parent_kind == Some(TagKind::Properties)
                        && item.properties_depth == Some(depth - 1) =>
                {
                    let mut value_kind = None;
                    let mut unit = String::new();
                    let mut enum_id_attr: Option<String> = None;
                    scan_attributes(element, reader, |key, value| {
                        match key {
                            "Type" => value_kind = Some(value.to_owned()),
                            "Unit" => {
                                unit.clear();
                                unit.push_str(value);
                            }
                            "EnumID" => enum_id_attr = Some(value.to_owned()),
                            _ => {}
                        }
                        Ok(())
                    })?;
                    if item.value.is_some() {
                        return Err("Duplicate direct TuneConfig Value".into());
                    }
                    item.value = Some(Value {
                        depth,
                        kind: value_kind,
                        unit,
                        enum_id: enum_id_attr.as_deref().map(number).transpose()?,
                    });
                    return Ok(());
                }
                TagKind::Address
                    if parent_kind == Some(TagKind::Value)
                        && item
                            .value
                            .as_ref()
                            .is_some_and(|value| value.depth == depth - 1) =>
                {
                    let mut base_attr: Option<String> = None;
                    let mut offset_attr: Option<String> = None;
                    scan_attributes(element, reader, |key, value| {
                        match key {
                            "Base" => base_attr = Some(value.to_owned()),
                            "Offset" => offset_attr = Some(value.to_owned()),
                            _ => {}
                        }
                        Ok(())
                    })?;
                    if item.address.is_some() {
                        return Err("Duplicate TuneConfig scalar address".into());
                    }
                    item.address = Some((
                        number(&require_attr(base_attr, "Base")?)?,
                        number(&require_attr(offset_attr, "Offset")?)?,
                    ));
                    return Ok(());
                }
                TagKind::DefaultLocale
                    if parent_kind == Some(TagKind::Properties)
                        && item.properties_depth == Some(depth - 1) =>
                {
                    let mut display_unit = None;
                    let mut display_dps: Option<String> = None;
                    scan_attributes(element, reader, |key, value| {
                        match key {
                            "DisplayUnit" => display_unit = Some(value.trim().to_owned()),
                            "DisplayDPS" => display_dps = Some(value.to_owned()),
                            _ => {}
                        }
                        Ok(())
                    })?;
                    if item.default_locale_seen {
                        return Err("Duplicate direct TuneConfig DefaultLocale".into());
                    }
                    item.default_locale_seen = true;
                    item.display_unit = display_unit;
                    if let Some(decimals) = display_dps {
                        let decimals: u8 = decimals
                            .parse()
                            .map_err(|_| "Invalid TuneConfig display decimals")?;
                        if decimals > 15 {
                            return Err(
                                "TuneConfig display precision above 15 decimals is unsupported"
                                    .into(),
                            );
                        }
                        item.decimals = Some(decimals);
                    }
                    return Ok(());
                }
                _ => {}
            }
        }

        // Still validate attribute syntax, count, UTF-8 and byte bounds on
        // uninterpreted elements without allocating a map.
        scan_attributes(element, reader, |_, _| Ok(()))
    }

    fn path_is(&self, path: &[TagKind]) -> bool {
        self.tags.len() == path.len()
            && self
                .tags
                .iter()
                .zip(path)
                .all(|(tag, expected)| tag.kind == *expected)
    }

    fn end(&mut self, name: &[u8]) -> Result<(), String> {
        let Some(last) = self.tags.last() else {
            return Err("Mismatched TuneConfig closing element".into());
        };
        if &self.tag_bytes[last.start..last.start + last.len] != name {
            return Err("Mismatched TuneConfig closing element".into());
        }
        let depth = self.tags.len();
        if self
            .current_enum
            .as_ref()
            .is_some_and(|table| table.depth == depth)
        {
            let table = self.current_enum.take().unwrap();
            if self
                .enums
                .insert(table.id, Arc::new(table.labels))
                .is_some()
            {
                return Err("Duplicate TuneConfig enum ID".into());
            }
        }
        if let Some(item) = self.items.pop_if(|item| item.depth == depth) {
            self.add_channel(item)?;
        }
        let popped = self.tags.pop().unwrap();
        self.tag_bytes.truncate(popped.start);
        if self.tags.is_empty() {
            self.root_closed = true;
        }
        Ok(())
    }

    fn add_channel(&mut self, item: Item) -> Result<(), String> {
        let Some(address) = item.address else {
            return Ok(());
        };
        let value = item
            .value
            .ok_or("TuneConfig scalar address lacks Value metadata")?;
        // Resource selectors have addresses but no scalar type. They cannot
        // silently become channels: a logging request for one is unresolved.
        if value.kind.is_none() && item.is_io_resource_param {
            return Ok(());
        }
        let data_type = match value.kind.as_deref() {
            Some("f32") => ValueType::F32,
            Some("u32") => ValueType::U32,
            Some("s32") => ValueType::I32,
            Some("s32e7") => ValueType::I32E7,
            Some("enum") => ValueType::Enum,
            kind => {
                return Err(format!(
                    "Unsupported addressed TuneConfig scalar type {kind:?} at {}",
                    item.path
                ));
            }
        };
        if data_type == ValueType::Enum && value.enum_id.is_none() {
            return Err(format!("Enum channel {} lacks EnumID", item.path));
        }
        self.consume_item()?;
        let mut path = item.path.as_str();
        // Table output wrappers may form more than one ItemValue alias. Each
        // resolved ancestor is a strictly shorter path, so cycles cannot loop.
        while let Some(ancestor) = self.items.iter().find(|ancestor| {
            ancestor.path.len() < path.len() && ancestor.output.as_deref() == Some(path)
        }) {
            path = &ancestor.path;
        }
        let name = path.replace('.', " ").trim().to_owned();
        if name.is_empty() {
            return Err("TuneConfig channel name cannot be blank".into());
        }
        let physical_unit = value.unit.trim().to_owned();
        let (unit, display_scale, display_offset) = if data_type == ValueType::Enum {
            (physical_unit, 1., 0.)
        } else {
            match item.display_unit.as_deref() {
                Some(display) => match locale_conversion(&physical_unit, display) {
                    Some((scale, offset)) => (display.to_owned(), scale, offset),
                    None => {
                        let warning = format!(
                            "Channel {name}: unsupported display conversion {:?} to {:?}; physical units retained",
                            physical_unit, display
                        );
                        self.text_budget(warning.len())?;
                        self.unit_conversion_warnings.insert(address, warning);
                        (physical_unit, 1., 0.)
                    }
                },
                None => (physical_unit, 1., 0.),
            }
        };
        self.text_budget(name.len() + unit.len())?;
        let display_decimals = item.decimals.unwrap_or(match data_type {
            ValueType::F32 => 3,
            ValueType::I32E7 => 7,
            _ => 0,
        });
        let definition = ChannelDefinition {
            name,
            unit,
            data_type,
            enum_labels: Arc::new(BTreeMap::new()),
            display_decimals,
            display_scale,
            display_offset,
        };
        if self
            .channels
            .insert(
                address,
                PendingChannel {
                    definition,
                    enum_id: value.enum_id,
                },
            )
            .is_some()
        {
            return Err(format!(
                "Duplicate TuneConfig mapped address {}:0x{:08x}",
                address.0, address.1
            ));
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Catalog, String> {
        if !self.root_seen || !self.root_closed || !self.tags.is_empty() {
            return Err("Incomplete TuneConfig XML document".into());
        }
        let mut channels = BTreeMap::new();
        let mut label_copies = 0usize;
        for (address, mut channel) in self.channels {
            if channel.definition.data_type == ValueType::Enum {
                let id = channel.enum_id.unwrap();
                let labels = self
                    .enums
                    .get(&id)
                    .ok_or_else(|| format!("Missing TuneConfig enum table {id}"))?;
                label_copies = label_copies
                    .checked_add(labels.len())
                    .filter(|count| *count <= MAX_LABEL_COPIES)
                    .ok_or("TuneConfig enum label-copy budget exceeded")?;
                for label in labels.values() {
                    self.owned_text = self
                        .owned_text
                        .checked_add(label.len())
                        .filter(|count| *count <= MAX_OWNED_TEXT_BYTES)
                        .ok_or("TuneConfig owned text budget exceeded")?;
                }
                channel.definition.enum_labels = Arc::clone(labels);
            }
            channels.insert(address, channel.definition);
        }
        Ok(Catalog {
            channels,
            events: self.events,
            sys_clock_hz: None,
            unit_conversion_warnings: self.unit_conversion_warnings,
        })
    }
}

/// Source/display pairs present in the matched TuneConfig and Tune LD fixture,
/// plus exact SI/Imperial unit definitions. Sign changes and %Trim's affine
/// offset were also checked against nonconstant vendor sample values.
fn locale_conversion(source: &str, display: &str) -> Option<(f64, f64)> {
    if source == display {
        return Some((1., 0.));
    }
    Some(match (source, display) {
        ("ratio", "%") | ("ratio/s", "%/s") | ("ratio/V", "%/V") => (100., 0.),
        ("ratio", "%Trim") => (100., -100.),
        ("ratio/Pa", "%/kPa")
        | ("ratio/deg", "%/1000deg")
        | ("ratio/(Pa.s)", "%/(kPa.s)")
        | ("ratio/(Pa/s)", "%/(kPa/s)") => (100_000., 0.),
        ("ratio/(m/s/s)", "%/G") => (100. * 9.80665, 0.),
        ("ratio/(deg/s)", "%/100rpm") => (60_000., 0.),
        ("ratio/(ratio.s)", "%/(%.s)") | ("ratio/(ratio/s)", "%/(%/s)") => (1., 0.),
        ("deg/(deg/s)", "deg/1000rpm") => (6000., 0.),
        ("deg/s", "rpm") | ("deg/s/s", "rpm/s") => (1. / 6., 0.),
        ("deg", "dBTDC" | "dADV") => (-1., 0.),
        ("deg", "dRTD" | "dATDC") => (1., 0.),
        ("rad", "deg") | ("rad/s", "deg/s") => (180. / std::f64::consts::PI, 0.),
        ("rad/s", "rpm") => (30. / std::f64::consts::PI, 0.),
        ("Pa", "kPa" | "kPa a") | ("dPa", "dkPa" | "kPa g") => (0.001, 0.),
        ("Pa", "MPa") => (1e-6, 0.),
        ("Pa", "bar" | "bar a") | ("dPa", "bar" | "bar g" | "dbar") => (1e-5, 0.),
        ("Pa", "psi" | "psi a") | ("dPa", "psi" | "psi g") => (1. / 6894.757293168, 0.),
        ("K", "C" | "degC" | "°C") => (1., -273.15),
        ("K", "F" | "degF" | "°F") => (1.8, -459.67),
        ("C" | "degC" | "°C", "F" | "degF" | "°F") => (1.8, 32.),
        ("kg/s", "g/s")
        | ("kg/mol", "g/mol")
        | ("m3", "l")
        | ("m3/s", "l/s")
        | ("m", "mm")
        | ("s", "ms")
        | ("V", "mV")
        | ("A", "mA") => (1000., 0.),
        ("kg/s", "g/min") | ("m3/s", "l/min") => (60_000., 0.),
        ("m3/s", "l/h" | "l/hr") => (3_600_000., 0.),
        ("kg", "mg") | ("s", "us" | "µs") | ("m3", "ml") | ("m3/s", "ml/s") => (1_000_000., 0.),
        ("m3/s", "ml/min") => (60_000_000., 0.),
        ("m3", "ul" | "µl") => (1_000_000_000., 0.),
        ("m", "km") | ("Hz", "kHz") => (0.001, 0.),
        ("m", "ft") => (1. / 0.3048, 0.),
        ("m", "in") => (1. / 0.0254, 0.),
        ("mm", "in") => (1. / 25.4, 0.),
        ("m/s", "km/h") => (3.6, 0.),
        ("m/s", "mph") => (1. / 0.44704, 0.),
        ("m/s/s", "G") => (1. / 9.80665, 0.),
        ("s", "hour") => (1. / 3600., 0.),
        ("Nm", "lb-ft" | "ft-lb") => (1. / 1.3558179483314004, 0.),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = r#"<TuneConfig><System><TargetModel><Events><Event Index="4" Period="0.05"/></Events></TargetModel></System><EnumTable Namespace="_DataType"><Enum ID="3"><EnumItem Name="Rückwärts" Value="-1"/><EnumItem Name="Neutral &amp; idle" Value="0"/></Enum></EnumTable><Device><Items><BuiltIn.GroupCompound Name="Gear"><Properties ItemValue="Gear.Value"/><Items><BuiltIn.Channel Name="Value"><Properties><Value Type="enum" EnumID="3"><Address Base="1" Offset="0x0100"/></Value><DefaultLocale DisplayDPS="0"/></Properties></BuiltIn.Channel></Items></BuiltIn.GroupCompound><BuiltIn.Channel Name="GPS Latitude"><Properties><Value Type="s32e7" Unit="deg"><Address Base="1" Offset="260"/></Value><DefaultLocale DisplayDPS="7"/></Properties></BuiltIn.Channel></Items></Device></TuneConfig>"#;

    #[test]
    fn resolves_address_types_aliases_signed_enums_unicode_and_rates() {
        let catalog = parse_catalog(XML.as_bytes(), 20).unwrap();
        assert_eq!(catalog.events[&4], 20.);
        assert_eq!(catalog.channels[&(1, 256)].name, "Gear");
        assert_eq!(catalog.channels[&(1, 256)].enum_labels[&-1], "Rückwärts");
        assert_eq!(
            catalog.channels[&(1, 256)].enum_labels[&0],
            "Neutral & idle"
        );
        let gps = &catalog.channels[&(1, 260)];
        assert_eq!(gps.data_type, ValueType::I32E7);
        assert_eq!(
            (
                gps.unit.as_str(),
                gps.display_decimals,
                gps.display_scale,
                gps.display_offset
            ),
            ("deg", 7, 1., 0.)
        );
        assert_eq!(catalog.sys_clock_hz, None);
    }

    #[test]
    fn rejects_duplicate_addresses_unknown_types_and_unresolved_enums() {
        let duplicate = XML.replace("Offset=\"260\"", "Offset=\"256\"");
        assert!(
            parse_catalog(duplicate.as_bytes(), 20)
                .unwrap_err()
                .contains("Duplicate")
        );
        assert!(
            parse_catalog(XML.replace("s32e7", "f64").as_bytes(), 20)
                .unwrap_err()
                .contains("Unsupported")
        );
        assert!(
            parse_catalog(XML.replace("EnumID=\"3\"", "EnumID=\"4\"").as_bytes(), 20)
                .unwrap_err()
                .contains("Missing")
        );
    }

    #[test]
    fn rejects_dtds_invalid_document_structure_and_invalid_rates() {
        for xml in [
            "<!DOCTYPE TuneConfig SYSTEM 'file:///private/secret'><TuneConfig/>",
            "<TuneConfig>",
            "<TuneConfig/><TuneConfig/>",
            "<Other/>",
            "text<TuneConfig/>",
            "<TuneConfig/>&amp;",
            "<TuneConfig>&#invalid;</TuneConfig>",
        ] {
            assert!(parse_catalog(xml.as_bytes(), 20).is_err(), "{xml}");
        }
        for period in ["0", "-1", "NaN", "inf", "1e-320"] {
            assert!(
                parse_catalog(XML.replace("0.05", period).as_bytes(), 20).is_err(),
                "{period}"
            );
        }
    }

    #[test]
    fn enforces_item_depth_and_attribute_budgets() {
        assert!(parse_catalog(XML.as_bytes(), 2).is_err());
        let deep = format!(
            "<TuneConfig>{}{}</TuneConfig>",
            "<x>".repeat(128),
            "</x>".repeat(128)
        );
        assert!(parse_catalog(deep.as_bytes(), 20).is_err());
        let oversized = format!(
            "<TuneConfig unused=\"{}\"/>",
            "x".repeat(MAX_ATTRIBUTE_BYTES + 1)
        );
        assert!(parse_catalog(oversized.as_bytes(), 20).is_err());
    }

    #[test]
    fn converts_explicit_locale_units_and_ignores_untyped_resource_selectors() {
        let xml = br#"<TuneConfig><Device><Items><BuiltIn.Channel Name="Throttle"><Properties><Value Type="f32" Unit="ratio"><Address Base="1" Offset="0"/></Value><DefaultLocale DisplayUnit="%" DisplayDPS="1"/></Properties></BuiltIn.Channel><BuiltIn.IOResourceParameter Name="Resource"><Properties><Value><Address Base="0" Offset="8"/></Value></Properties></BuiltIn.IOResourceParameter></Items></Device></TuneConfig>"#;
        let catalog = parse_catalog(xml, 10).unwrap();
        assert_eq!(catalog.channels.len(), 1);
        let channel = &catalog.channels[&(1, 0)];
        assert_eq!(channel.unit, "%");
        assert_eq!(channel.display_scale, 100.);
        assert_eq!(channel.display_decimals, 1);
    }

    #[test]
    fn resolves_chained_table_aliases_and_affine_units() {
        let xml = br#"<TuneConfig><Device><Items><BuiltIn.GroupCompound Name="Engine"><Properties ItemValue="Engine.Value"/><Items><BuiltIn.Table Name="Value"><Properties ItemValue="Engine.Value.Value"/><Items><BuiltIn.Channel Name="Value"><Properties><Value Type="f32" Unit="ratio"><Address Base="1" Offset="0"/></Value><DefaultLocale DisplayUnit="%Trim"/></Properties></BuiltIn.Channel></Items></BuiltIn.Table></Items></BuiltIn.GroupCompound></Items></Device></TuneConfig>"#;
        let catalog = parse_catalog(xml, 10).unwrap();
        let channel = &catalog.channels[&(1, 0)];
        assert_eq!(channel.name, "Engine");
        assert_eq!(channel.unit, "%Trim");
        assert_eq!(channel.display_scale, 100.);
        assert_eq!(channel.display_offset, -100.);
        assert!((1.05 * channel.display_scale + channel.display_offset - 5.).abs() < 1e-12);
        assert_eq!(locale_conversion("deg", "dADV"), Some((-1., 0.)));
        assert_eq!(locale_conversion("m/s", "mph"), Some((1. / 0.44704, 0.)));
        assert_eq!(locale_conversion("m/s/s", "G"), Some((1. / 9.80665, 0.)));
        assert_eq!(locale_conversion("s", "hour"), Some((1. / 3600., 0.)));
    }

    #[test]
    fn unknown_locale_conversion_keeps_physical_unit_and_addressed_warning() {
        let xml = br#"<TuneConfig><Device><Items><BuiltIn.Channel Name="Sensor"><Properties><Value Type="f32" Unit="mystery"><Address Base="1" Offset="4"/></Value><DefaultLocale DisplayUnit="%"/></Properties></BuiltIn.Channel></Items></Device></TuneConfig>"#;
        let catalog = parse_catalog(xml, 10).unwrap();
        let channel = &catalog.channels[&(1, 4)];
        assert_eq!(channel.unit, "mystery");
        assert_eq!((channel.display_scale, channel.display_offset), (1., 0.));
        assert!(catalog.unit_conversion_warnings[&(1, 4)].contains("physical units retained"));
        assert!(catalog.unit_conversion_warnings[&(1, 4)].contains("Sensor"));
    }

    #[test]
    fn snaps_decimal_reciprocal_event_rates_and_rejects_duplicate_default_locale() {
        let xml = br#"<TuneConfig><System><TargetModel><Events><Event Index="1" Period="0.014705882"/><Event Index="2" Period="0.02040816326530612"/><Event Index="3" Period="0.016666667"/></Events></TargetModel></System></TuneConfig>"#;
        let catalog = parse_catalog(xml, 20).unwrap();
        assert_eq!(catalog.events[&1], 68.0);
        assert_eq!(catalog.events[&2], 49.0);
        assert_eq!(catalog.events[&3], 60.0);

        let dup_locale = br#"<TuneConfig><Device><Items><BuiltIn.Channel Name="Temp"><Properties><Value Type="f32" Unit="K"><Address Base="1" Offset="0"/></Value><DefaultLocale DisplayUnit="C"/><DefaultLocale DisplayDPS="1"/></Properties></BuiltIn.Channel></Items></Device></TuneConfig>"#;
        assert!(
            parse_catalog(dup_locale, 20)
                .unwrap_err()
                .contains("Duplicate direct TuneConfig DefaultLocale")
        );
        assert_eq!(locale_conversion("K", "degC"), Some((1., -273.15)));
        assert_eq!(locale_conversion("Pa", "bar"), Some((1e-5, 0.)));
        assert_eq!(locale_conversion("s", "ms"), Some((1000., 0.)));
    }

    #[test]
    fn extended_locale_conversions_are_physically_exact_and_fit_ld_units() {
        let cases: &[(&str, &str, f64, f64)] = &[
            ("m", "mm", 1.0, 1000.0),
            ("m", "km", 1000.0, 1.0),
            ("m", "in", 0.0254, 1.0),
            ("m", "ft", 0.3048, 1.0),
            ("mm", "in", 25.4, 1.0),
            ("kg/s", "g/s", 1.0, 1000.0),
            ("kg/s", "g/min", 1.0, 60_000.0),
            ("m3", "l", 1.0, 1000.0),
            ("m3", "ml", 1e-3, 1000.0),
            ("m3", "ul", 1e-6, 1000.0),
            ("m3/s", "l/min", 1e-3 / 60.0, 1.0),
            ("m3/s", "l/h", 1e-3 / 3600.0, 1.0),
            ("m3/s", "ml/min", 1e-6 / 60.0, 1.0),
            ("rad/s", "rpm", std::f64::consts::TAU, 60.0),
            ("rad/s", "deg/s", std::f64::consts::PI, 180.0),
            ("rad", "deg", std::f64::consts::PI, 180.0),
            ("deg/s", "rpm", 360.0, 60.0),
            ("Nm", "lb-ft", 1.355_817_948_331_400_4, 1.0),
            ("Nm", "ft-lb", 1.355_817_948_331_400_4, 1.0),
            ("V", "mV", 1.0, 1000.0),
            ("A", "mA", 1.0, 1000.0),
            ("Hz", "kHz", 1000.0, 1.0),
            ("Pa", "psi", 6_894.757_293_168, 1.0),
            ("Pa", "MPa", 1_000_000.0, 1.0),
            ("dPa", "bar g", 100_000.0, 1.0),
            ("s", "us", 1e-6, 1.0),
            ("s", "hour", 3600.0, 1.0),
            ("m/s", "km/h", 1.0, 3.6),
            ("m/s", "mph", 0.44704, 1.0),
            ("m/s/s", "G", 9.80665, 1.0),
            ("K", "F", 273.15, 32.0),
            ("K", "degF", 373.15, 212.0),
            ("C", "F", 100.0, 212.0),
        ];
        for &(physical, display, input, expected) in cases {
            assert!(
                display.len() <= 12,
                "display unit {display:?} exceeds LD 12-byte limit"
            );
            let (scale, offset) = locale_conversion(physical, display)
                .unwrap_or_else(|| panic!("missing conversion {physical} -> {display}"));
            let actual = input * scale + offset;
            assert!(
                (actual - expected).abs() < 1e-9,
                "{physical} -> {display}: {input} -> {actual} != {expected}"
            );
        }
    }

    #[test]
    fn optional_real_catalog_fixture_matches_known_structure() {
        let Some(path) = std::env::var_os("I3RS_M1_CATALOG_XML") else {
            return;
        };
        let xml = std::fs::read(path).unwrap();
        let catalog = parse_catalog(&xml, 20_000).unwrap();
        assert_eq!(catalog.events[&4], 20.);
        assert_eq!(catalog.channels[&(1, 0x300)].data_type, ValueType::F32);
        assert_eq!(catalog.channels[&(1, 0x300)].name, "Engine Speed");
        assert_eq!(catalog.channels[&(1, 0x300)].unit, "rpm");
        assert_eq!(catalog.channels[&(1, 0x300)].display_scale, 1. / 6.);
        assert_eq!(catalog.channels[&(1, 0x1fac)].data_type, ValueType::I32E7);
        assert!(catalog.channels.len() > 3000);
    }
}
