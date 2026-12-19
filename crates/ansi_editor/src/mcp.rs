use crate::{glyph, image_export};
use ansi_core::{
    ans_io::Document,
    canvas::{Canvas, Cell, Color, History},
    encoding::Encoding,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use eframe::egui::FontDefinitions;
use serde_json::{json, Value};
use std::{
    fs::File,
    io::{self, BufRead, Read, Write},
    path::{Component, Path, PathBuf},
};

const MAX_CELLS_PER_TOOL: usize = 50_000;
const MAX_INPUT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;
const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

struct Server {
    root: PathBuf,
    document: Document,
    history: History,
    fonts: FontDefinitions,
}

impl Server {
    fn new(root: PathBuf, mut fonts: FontDefinitions) -> Result<Self, String> {
        let root = root
            .canonicalize()
            .map_err(|error| format!("Could not resolve MCP workspace root: {error}"))?;
        if !root.is_dir() {
            return Err("MCP workspace root must be a directory.".into());
        }
        if !fonts.font_data.contains_key(glyph::FONT_NAME) {
            glyph::fonts(&mut fonts);
        }
        Ok(Self {
            root,
            document: Document::new(
                Canvas::new(80, 25).map_err(|error| error.to_string())?,
                None,
            ),
            history: History::default(),
            fonts,
        })
    }

    fn resolve_path(&self, value: &str, writing: bool) -> Result<PathBuf, String> {
        let relative = Path::new(value);
        if relative.as_os_str().is_empty()
            || relative.is_absolute()
            || relative.components().any(|component| {
                matches!(
                    component,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return Err("File paths must be relative to the configured MCP workspace root.".into());
        }

        let candidate = self.root.join(relative);
        let resolved = match std::fs::symlink_metadata(&candidate) {
            Ok(_) => candidate
                .canonicalize()
                .map_err(|error| format!("Could not resolve file path: {error}"))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound && writing => {
                let name = relative.file_name().ok_or("File path must name a file.")?;
                let parent = candidate
                    .parent()
                    .ok_or("File path must be inside the MCP workspace root.")?
                    .canonicalize()
                    .map_err(|error| format!("Could not resolve destination directory: {error}"))?;
                parent.join(name)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err("File does not exist inside the MCP workspace root.".into());
            }
            Err(error) => return Err(format!("Could not inspect file path: {error}")),
        };

        if !resolved.starts_with(&self.root) {
            return Err("File path resolves outside the configured MCP workspace root.".into());
        }
        Ok(resolved)
    }

    fn call_tool(&mut self, name: &str, args: &Value) -> Result<Vec<Value>, String> {
        match name {
            "new_canvas" => {
                let width = number(args, "width")?;
                let height = number(args, "height")?;
                self.document = Document::new(
                    Canvas::new(width, height).map_err(|error| error.to_string())?,
                    None,
                );
                self.history = History::default();
                Ok(text_content(format!(
                    "Created a {width} x {height} canvas."
                )))
            }
            "resize" => {
                let width = number(args, "width")?;
                let height = number(args, "height")?;
                self.history
                    .resize(&mut self.document.canvas, width, height)
                    .map_err(|error| error.to_string())?;
                Ok(text_content(format!("Canvas is now {width} x {height}.")))
            }
            "set_cells" => {
                let cells = args
                    .get("cells")
                    .and_then(Value::as_array)
                    .ok_or("'cells' must be an array.")?;
                if cells.len() > MAX_CELLS_PER_TOOL {
                    return Err(format!(
                        "A single request can set at most {MAX_CELLS_PER_TOOL} cells."
                    ));
                }
                let mut updates = Vec::with_capacity(cells.len());
                for (index, value) in cells.iter().enumerate() {
                    let x =
                        number(value, "x").map_err(|error| format!("cells[{index}]: {error}"))?;
                    let y =
                        number(value, "y").map_err(|error| format!("cells[{index}]: {error}"))?;
                    let cell =
                        parse_cell(value).map_err(|error| format!("cells[{index}]: {error}"))?;
                    if self.document.canvas.get(x, y).is_none() {
                        return Err(format!(
                            "cells[{index}] is outside the {} x {} canvas.",
                            self.document.canvas.width(),
                            self.document.canvas.height()
                        ));
                    }
                    updates.push((x, y, cell));
                }
                self.history.paint_many(&mut self.document.canvas, updates);
                Ok(text_content(format!(
                    "Applied {} cell updates.",
                    cells.len()
                )))
            }
            "draw_text" => {
                let x = number(args, "x")?;
                let y = number(args, "y")?;
                let text = args
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or("'text' must be a string.")?;
                if text.chars().count() > MAX_CELLS_PER_TOOL {
                    return Err(format!(
                        "A single request can draw at most {MAX_CELLS_PER_TOOL} characters."
                    ));
                }
                let mut style = args.clone();
                if let Some(object) = style.as_object_mut() {
                    object.insert("ch".into(), Value::String(" ".into()));
                }
                let cell = parse_cell(&style)?;
                let mut cursor = (x, y);
                let mut updates = Vec::new();
                for ch in text.chars() {
                    if ch == '\n' {
                        cursor.0 = x;
                        cursor.1 = cursor
                            .1
                            .checked_add(1)
                            .ok_or("Text extends beyond the canvas.")?;
                        continue;
                    }
                    if ch.is_control() {
                        return Err(format!(
                            "Text contains unsupported control character U+{:04X}.",
                            ch as u32
                        ));
                    }
                    if self.document.canvas.get(cursor.0, cursor.1).is_none() {
                        return Err(format!(
                            "Text extends beyond the {} x {} canvas at ({}, {}).",
                            self.document.canvas.width(),
                            self.document.canvas.height(),
                            cursor.0,
                            cursor.1
                        ));
                    }
                    updates.push((cursor.0, cursor.1, Cell { ch, ..cell }));
                    cursor.0 = cursor.0.checked_add(1).ok_or("Text is too wide.")?;
                }
                let count = updates.len();
                self.history.paint_many(&mut self.document.canvas, updates);
                Ok(text_content(format!("Drew {count} characters.")))
            }
            "fill_rect" => {
                let x = number(args, "x")?;
                let y = number(args, "y")?;
                let width = number(args, "width")?;
                let height = number(args, "height")?;
                let count = width.checked_mul(height).ok_or("Rectangle is too large.")?;
                if width == 0 || height == 0 || count > MAX_CELLS_PER_TOOL {
                    return Err(format!(
                        "Rectangle dimensions must be nonzero and cover at most {MAX_CELLS_PER_TOOL} cells."
                    ));
                }
                if x.checked_add(width)
                    .filter(|&end| end <= self.document.canvas.width())
                    .is_none()
                    || y.checked_add(height)
                        .filter(|&end| end <= self.document.canvas.height())
                        .is_none()
                {
                    return Err("Rectangle must fit entirely inside the canvas.".into());
                }
                let cell = parse_cell(args.get("cell").ok_or("'cell' must be provided.")?)?;
                let updates = (y..y + height)
                    .flat_map(|row| (x..x + width).map(move |column| (column, row, cell)));
                self.history.paint_many(&mut self.document.canvas, updates);
                Ok(text_content(format!(
                    "Filled a {width} x {height} rectangle."
                )))
            }
            "get_canvas" => {
                let x = number(args, "x")?;
                let y = number(args, "y")?;
                let width = number(args, "width")?;
                let height = number(args, "height")?;
                let count = width.checked_mul(height).ok_or("Region is too large.")?;
                if width == 0 || height == 0 || count > MAX_CELLS_PER_TOOL {
                    return Err(format!(
                        "Region dimensions must be nonzero and cover at most {MAX_CELLS_PER_TOOL} cells."
                    ));
                }
                if x.checked_add(width)
                    .filter(|&end| end <= self.document.canvas.width())
                    .is_none()
                    || y.checked_add(height)
                        .filter(|&end| end <= self.document.canvas.height())
                        .is_none()
                {
                    return Err("Region must fit entirely inside the canvas.".into());
                }
                let rows: Vec<Vec<Value>> = (y..y + height)
                    .map(|row| {
                        (x..x + width)
                            .map(|column| {
                                cell_json(*self.document.canvas.get(column, row).unwrap())
                            })
                            .collect()
                    })
                    .collect();
                Ok(text_content(
                    serde_json::to_string(&json!({
                        "x": x,
                        "y": y,
                        "width": width,
                        "height": height,
                        "rows": rows,
                    }))
                    .map_err(|error| format!("Could not serialize canvas region: {error}"))?,
                ))
            }
            "undo" => {
                let changed = self.history.undo(&mut self.document.canvas);
                Ok(text_content(if changed {
                    "Undid the last edit."
                } else {
                    "Nothing to undo."
                }))
            }
            "redo" => {
                let changed = self.history.redo(&mut self.document.canvas);
                Ok(text_content(if changed {
                    "Redid the last edit."
                } else {
                    "Nothing to redo."
                }))
            }
            "load_file" => {
                let path = self.resolve_path(string(args, "path")?, false)?;
                let encoding = parse_encoding(string(args, "encoding")?)?;
                let mut bytes = Vec::new();
                File::open(&path)
                    .map_err(|error| format!("Could not open file: {error}"))?
                    .take(MAX_INPUT_BYTES + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|error| format!("Could not read file: {error}"))?;
                if bytes.len() as u64 > MAX_INPUT_BYTES {
                    return Err(format!(
                        "File exceeds the {MAX_INPUT_BYTES}-byte MCP load limit."
                    ));
                }
                let document = ansi_core::file_io::load(&path, &bytes, encoding)?;
                let actual_encoding = if ansi_core::mec::matches_path(&path) {
                    Encoding::Cp437
                } else {
                    encoding
                };
                let width = document.canvas.width();
                let height = document.canvas.height();
                self.document = document;
                self.history = History::default();
                Ok(text_content(format!(
                    "Loaded {} ({width} x {height}) using {}.",
                    path.strip_prefix(&self.root).unwrap_or(&path).display(),
                    encoding_name(actual_encoding)
                )))
            }
            "save_file" => {
                let path = self.resolve_path(string(args, "path")?, true)?;
                let encoding = parse_encoding(string(args, "encoding")?)?;
                let bytes = ansi_core::file_io::save(&path, &self.document, encoding)?;
                let actual_encoding = if ansi_core::mec::matches_path(&path) {
                    Encoding::Cp437
                } else {
                    encoding
                };
                std::fs::write(&path, bytes)
                    .map_err(|error| format!("Could not save file: {error}"))?;
                Ok(text_content(format!(
                    "Saved {} using {}.",
                    path.strip_prefix(&self.root).unwrap_or(&path).display(),
                    encoding_name(actual_encoding)
                )))
            }
            "render_png" => self.render_png(args),
            _ => Err(format!("Unknown tool '{name}'.")),
        }
    }

    fn render_png(&self, args: &Value) -> Result<Vec<Value>, String> {
        let region_values = ["x", "y", "width", "height"].map(|key| args.get(key));
        let has_region = region_values.iter().any(Option::is_some);
        let document = if has_region {
            if region_values.iter().any(Option::is_none) {
                return Err("Provide all of x, y, width, and height for a preview region.".into());
            }
            let x = number(args, "x")?;
            let y = number(args, "y")?;
            let width = number(args, "width")?;
            let height = number(args, "height")?;
            if width == 0
                || height == 0
                || x.checked_add(width)
                    .filter(|&end| end <= self.document.canvas.width())
                    .is_none()
                || y.checked_add(height)
                    .filter(|&end| end <= self.document.canvas.height())
                    .is_none()
            {
                return Err("Preview region must be nonempty and inside the canvas.".into());
            }
            let mut canvas = Canvas::new(width, height).map_err(|error| error.to_string())?;
            for row in 0..height {
                for column in 0..width {
                    canvas.set(
                        column,
                        row,
                        *self.document.canvas.get(x + column, y + row).unwrap(),
                    );
                }
            }
            Document::new(canvas, self.document.sauce.clone())
        } else {
            Document::new(self.document.canvas.clone(), self.document.sauce.clone())
        };
        let image = image_export::render(&document, None, self.fonts.clone())?;
        let mut cursor = io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .map_err(|error| format!("Could not encode PNG preview: {error}"))?;
        let encoded = STANDARD.encode(cursor.into_inner());
        Ok(vec![
            json!({"type": "text", "text": "Rendered the current canvas as PNG."}),
            json!({"type": "image", "data": encoded, "mimeType": "image/png"}),
        ])
    }

    fn handle_line(&mut self, line: &[u8]) -> Option<Value> {
        let request: Value = match serde_json::from_slice(line) {
            Ok(request) => request,
            Err(error) => {
                return Some(rpc_error(
                    Value::Null,
                    -32700,
                    &format!("Parse error: {error}"),
                ));
            }
        };
        let Some(object) = request.as_object() else {
            return Some(rpc_error(Value::Null, -32600, "Invalid Request"));
        };
        let id = object.get("id").cloned();
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return id.map(|id| rpc_error(id, -32600, "Invalid Request"));
        }
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            return id.map(|id| rpc_error(id, -32600, "Invalid Request"));
        };
        if method.starts_with("notifications/") {
            return None;
        }
        let Some(id) = id else {
            return None;
        };
        let params = object.get("params").unwrap_or(&Value::Null);
        let result = match method {
            "initialize" => self.initialize(params),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": tool_definitions()})),
            "tools/call" => {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| (-32602, "Missing tool name.".to_owned()));
                match name {
                    Ok(name) => {
                        let arguments = params.get("arguments").unwrap_or(&Value::Null);
                        match self.call_tool(name, arguments) {
                            Ok(content) => Ok(json!({"content": content})),
                            Err(error) => Ok(json!({
                                "content": text_content(error),
                                "isError": true
                            })),
                        }
                    }
                    Err(error) => Err(error),
                }
            }
            _ => Err((-32601, format!("Method not found: {method}"))),
        };
        Some(match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, message)) => rpc_error(id, code, &message),
        })
    }

    fn initialize(&self, params: &Value) -> Result<Value, (i64, String)> {
        let requested = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "Missing MCP protocolVersion.".to_owned()))?;
        if !PROTOCOL_VERSIONS.contains(&requested) {
            return Err((
                -32602,
                format!("Unsupported MCP protocol version '{requested}'."),
            ));
        }
        Ok(json!({
            "protocolVersion": requested,
            "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": {"name": "adraw", "version": env!("CARGO_PKG_VERSION")}
        }))
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "new_canvas",
            "description": "Create a blank ANSI canvas. Dimensions are measured in character cells.",
            "inputSchema": object_schema(json!({
                "width": {"type": "integer", "minimum": 1},
                "height": {"type": "integer", "minimum": 1}
            }), ["width", "height"])
        },
        {
            "name": "resize",
            "description": "Resize the canvas while preserving cells that still fit. This is undoable.",
            "inputSchema": object_schema(json!({
                "width": {"type": "integer", "minimum": 1},
                "height": {"type": "integer", "minimum": 1}
            }), ["width", "height"])
        },
        {
            "name": "set_cells",
            "description": "Paint up to 50000 cells in one undoable edit. Coordinates are zero-based. Colors use ansi:N (0-15), indexed:N (0-255), or rgb:R,G,B.",
            "inputSchema": object_schema(json!({
                "cells": {"type": "array", "maxItems": 50000, "items": cell_schema()}
            }), ["cells"])
        },
        {
            "name": "draw_text",
            "description": "Draw text from a zero-based cell position. Newlines start a new row at the original x position. Colors use ansi:N, indexed:N, or rgb:R,G,B.",
            "inputSchema": object_schema(json!({
                "x": {"type": "integer", "minimum": 0},
                "y": {"type": "integer", "minimum": 0},
                "text": {"type": "string"},
                "fg": color_schema(),
                "bg": color_schema(),
                "bold": {"type": "boolean"},
                "blink": {"type": "boolean"},
                "inverse": {"type": "boolean"},
                "underline": {"type": "boolean"}
            }), ["x", "y", "text"])
        },
        {
            "name": "fill_rect",
            "description": "Fill a nonempty in-bounds rectangle of cells as one undoable edit.",
            "inputSchema": object_schema(json!({
                "x": {"type": "integer", "minimum": 0},
                "y": {"type": "integer", "minimum": 0},
                "width": {"type": "integer", "minimum": 1},
                "height": {"type": "integer", "minimum": 1},
                "cell": paint_cell_schema()
            }), ["x", "y", "width", "height", "cell"])
        },
        {
            "name": "get_canvas",
            "description": "Read a rectangular region as JSON rows of cells. Coordinates are zero-based; regions are limited to 50000 cells.",
            "inputSchema": object_schema(json!({
                "x": {"type": "integer", "minimum": 0},
                "y": {"type": "integer", "minimum": 0},
                "width": {"type": "integer", "minimum": 1},
                "height": {"type": "integer", "minimum": 1}
            }), ["x", "y", "width", "height"])
        },
        {
            "name": "undo",
            "description": "Undo the latest canvas edit.",
            "inputSchema": object_schema(json!({}), [])
        },
        {
            "name": "redo",
            "description": "Redo the latest undone canvas edit.",
            "inputSchema": object_schema(json!({}), [])
        },
        {
            "name": "load_file",
            "description": "Load an ANSI/ASC or MECCA (.mec) artwork file relative to the configured workspace root. Choose cp437 or utf8 for ANSI/ASC; MECCA is always CP437.",
            "inputSchema": object_schema(json!({
                "path": {"type": "string"},
                "encoding": {"type": "string", "enum": ["cp437", "utf8"]}
            }), ["path", "encoding"])
        },
        {
            "name": "save_file",
            "description": "Save the current canvas as ANSI/ASC or MECCA (.mec) relative to the configured workspace root. Existing SAUCE fields are preserved. Choose cp437 or utf8 for ANSI/ASC; MECCA is always CP437.",
            "inputSchema": object_schema(json!({
                "path": {"type": "string"},
                "encoding": {"type": "string", "enum": ["cp437", "utf8"]}
            }), ["path", "encoding"])
        },
        {
            "name": "render_png",
            "description": "Render the canvas as a PNG image. Optionally provide all of x, y, width, and height to render a cell region.",
            "inputSchema": object_schema(json!({
                "x": {"type": "integer", "minimum": 0},
                "y": {"type": "integer", "minimum": 0},
                "width": {"type": "integer", "minimum": 1},
                "height": {"type": "integer", "minimum": 1}
            }), [])
        }
    ])
}

fn cell_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "x": {"type": "integer", "minimum": 0},
            "y": {"type": "integer", "minimum": 0},
            "ch": {"type": "string", "minLength": 1, "maxLength": 1},
            "fg": color_schema(),
            "bg": color_schema(),
            "bold": {"type": "boolean"},
            "blink": {"type": "boolean"},
            "inverse": {"type": "boolean"},
            "underline": {"type": "boolean"}
        },
        "required": ["x", "y", "ch"],
        "additionalProperties": false
    })
}

fn paint_cell_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "ch": {"type": "string", "minLength": 1, "maxLength": 1},
            "fg": color_schema(),
            "bg": color_schema(),
            "bold": {"type": "boolean"},
            "blink": {"type": "boolean"},
            "inverse": {"type": "boolean"},
            "underline": {"type": "boolean"}
        },
        "required": ["ch"],
        "additionalProperties": false
    })
}

fn color_schema() -> Value {
    json!({
        "type": "string",
        "description": "Color as ansi:N (0-15), indexed:N (0-255), or rgb:R,G,B."
    })
}

fn object_schema<const N: usize>(properties: Value, required: [&str; N]) -> Value {
    let required = required.to_vec();
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

fn number(value: &Value, key: &str) -> Result<usize, String> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|number| usize::try_from(number).ok())
        .ok_or_else(|| format!("'{key}' must be a nonnegative integer."))
}

fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("'{key}' must be a string."))
}

fn parse_color(value: Option<&Value>, default: Color, key: &str) -> Result<Color, String> {
    let Some(value) = value else {
        return Ok(default);
    };
    let input = value
        .as_str()
        .ok_or_else(|| format!("'{key}' must be a color string."))?;
    if let Some(number) = input.strip_prefix("ansi:") {
        let number = number
            .parse::<u8>()
            .map_err(|_| format!("'{key}' ANSI color must be in 0..=15."))?;
        if number <= 15 {
            return Ok(Color::Ansi(number));
        }
    } else if let Some(number) = input.strip_prefix("indexed:") {
        return number
            .parse::<u8>()
            .map(Color::Indexed)
            .map_err(|_| format!("'{key}' indexed color must be in 0..=255."));
    } else if let Some(rgb) = input.strip_prefix("rgb:") {
        let components: Result<Vec<u8>, _> = rgb.split(',').map(str::parse::<u8>).collect();
        let components = components.map_err(|_| format!("'{key}' RGB color must be rgb:R,G,B."))?;
        if let [red, green, blue] = components.as_slice() {
            return Ok(Color::Rgb(*red, *green, *blue));
        }
    }
    Err(format!(
        "'{key}' must be ansi:0..15, indexed:0..255, or rgb:R,G,B."
    ))
}

fn parse_cell(value: &Value) -> Result<Cell, String> {
    let ch = string(value, "ch")?;
    let mut chars = ch.chars();
    let ch = chars.next().ok_or("'ch' must contain one character.")?;
    if chars.next().is_some() || ch.is_control() {
        return Err("'ch' must contain exactly one non-control character.".into());
    }
    Ok(Cell {
        ch,
        ..parse_cell_style(value)?
    })
}

fn parse_cell_style(value: &Value) -> Result<Cell, String> {
    let boolean = |key| -> Result<bool, String> {
        value
            .get(key)
            .map(|field| {
                field
                    .as_bool()
                    .ok_or_else(|| format!("'{key}' must be a boolean."))
            })
            .unwrap_or(Ok(false))
    };
    Ok(Cell {
        fg: parse_color(value.get("fg"), Cell::default().fg, "fg")?,
        bg: parse_color(value.get("bg"), Cell::default().bg, "bg")?,
        attrs: ansi_core::canvas::Attributes {
            bold: boolean("bold")?,
            blink: boolean("blink")?,
            inverse: boolean("inverse")?,
            underline: boolean("underline")?,
        },
        ..Cell::default()
    })
}

fn cell_json(cell: Cell) -> Value {
    json!({
        "ch": cell.ch.to_string(),
        "fg": color_string(cell.fg),
        "bg": color_string(cell.bg),
        "bold": cell.attrs.bold,
        "blink": cell.attrs.blink,
        "inverse": cell.attrs.inverse,
        "underline": cell.attrs.underline
    })
}

fn color_string(color: Color) -> String {
    match color {
        Color::Ansi(number) => format!("ansi:{number}"),
        Color::Indexed(number) => format!("indexed:{number}"),
        Color::Rgb(red, green, blue) => format!("rgb:{red},{green},{blue}"),
    }
}

fn parse_encoding(value: &str) -> Result<Encoding, String> {
    match value {
        "cp437" => Ok(Encoding::Cp437),
        "utf8" => Ok(Encoding::Utf8),
        _ => Err("Encoding must be 'cp437' or 'utf8'.".into()),
    }
}

fn encoding_name(encoding: Encoding) -> &'static str {
    match encoding {
        Encoding::Cp437 => "CP437",
        Encoding::Utf8 => "UTF-8",
    }
}

fn text_content(text: impl Into<String>) -> Vec<Value> {
    vec![json!({"type": "text", "text": text.into()})]
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message}
    })
}

pub fn run(root: PathBuf, fonts: FontDefinitions) -> i32 {
    let mut server = match Server::new(root, fonts) {
        Ok(server) => server,
        Err(error) => {
            eprintln!("adraw: {error}");
            return 2;
        }
    };
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut input = stdin.lock();
    let mut output = stdout.lock();
    let mut line = Vec::new();
    loop {
        let oversized = match read_request_line(&mut input, &mut line) {
            Ok(None) => return 0,
            Ok(Some(oversized)) => oversized,
            Err(error) => {
                eprintln!("adraw: MCP input failed: {error}");
                return 1;
            }
        };
        if oversized {
            if let Err(error) = write_response(
                &mut output,
                &rpc_error(
                    Value::Null,
                    -32600,
                    "Request exceeds the 8 MiB MCP message limit.",
                ),
            ) {
                eprintln!("adraw: MCP output failed: {error}");
                return 1;
            }
            continue;
        }
        while matches!(line.last(), Some(b'\r' | b'\n')) {
            line.pop();
        }
        if line.is_empty() {
            continue;
        }
        if let Some(response) = server.handle_line(&line) {
            if let Err(error) = write_response(&mut output, &response) {
                eprintln!("adraw: MCP output failed: {error}");
                return 1;
            }
        }
    }
}

fn read_request_line<R: BufRead>(input: &mut R, line: &mut Vec<u8>) -> io::Result<Option<bool>> {
    line.clear();
    let mut read_any = false;
    let mut oversized = false;
    loop {
        let available = input.fill_buf()?;
        if available.is_empty() {
            return Ok(read_any.then_some(oversized));
        }
        let length = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        let terminated = available[length - 1] == b'\n';
        if !oversized {
            if line.len().saturating_add(length) > MAX_REQUEST_BYTES {
                oversized = true;
                line.clear();
            } else {
                line.extend_from_slice(&available[..length]);
            }
        }
        read_any = true;
        input.consume(length);
        if terminated {
            return Ok(Some(oversized));
        }
    }
}

fn write_response<W: Write>(output: &mut W, response: &Value) -> io::Result<()> {
    let encoded = serde_json::to_vec(response).map_err(io::Error::other)?;
    output.write_all(&encoded)?;
    output.write_all(b"\n")?;
    output.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> (tempfile::TempDir, Server) {
        let root = tempfile::tempdir().unwrap();
        let server = Server::new(root.path().to_path_buf(), FontDefinitions::default()).unwrap();
        (root, server)
    }

    #[test]
    fn paths_cannot_escape_the_configured_root() {
        let (root, server) = server();
        let outside = tempfile::tempdir().unwrap();
        assert!(server.resolve_path("../outside.ans", true).is_err());
        assert!(server
            .resolve_path(outside.path().join("outside.ans").to_str().unwrap(), true)
            .is_err());
        assert!(server
            .resolve_path("missing/subdir/file.ans", true)
            .is_err());
        let path = server.resolve_path("art/file.ans", true);
        assert!(path.is_err());
        std::fs::create_dir(root.path().join("art")).unwrap();
        assert_eq!(
            server.resolve_path("art/file.ans", true).unwrap(),
            root.path()
                .join("art")
                .canonicalize()
                .unwrap()
                .join("file.ans")
        );
    }

    #[test]
    fn rejects_invalid_cell_batches_before_changing_the_canvas() {
        let (_root, mut server) = server();
        let result = server.call_tool(
            "set_cells",
            &json!({"cells": [
                {"x": 0, "y": 0, "ch": "A"},
                {"x": 80, "y": 0, "ch": "B"}
            ]}),
        );
        assert!(result.is_err());
        assert_eq!(server.document.canvas.get(0, 0).unwrap().ch, ' ');
    }

    #[test]
    fn text_drawing_is_undoable_and_does_not_clip() {
        let (_root, mut server) = server();
        server
            .call_tool(
                "draw_text",
                &json!({"x": 1, "y": 1, "text": "Hi", "fg": "ansi:14"}),
            )
            .unwrap();
        assert_eq!(server.document.canvas.get(1, 1).unwrap().ch, 'H');
        assert_eq!(
            server.document.canvas.get(1, 1).unwrap().fg,
            Color::Ansi(14)
        );
        server.history.undo(&mut server.document.canvas);
        assert_eq!(server.document.canvas.get(1, 1).unwrap().ch, ' ');
        assert!(server
            .call_tool("draw_text", &json!({"x": 79, "y": 0, "text": "AB"}))
            .is_err());
    }

    #[test]
    fn responds_to_initialization_and_suppresses_notifications() {
        let (_root, mut server) = server();
        let response = server
            .handle_line(
                br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
            )
            .unwrap();
        assert_eq!(response["result"]["protocolVersion"], "2025-11-25");
        assert!(server
            .handle_line(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .is_none());
        let response = server
            .handle_line(br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .unwrap();
        let tools = response["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 11);
        let fill = tools
            .iter()
            .find(|tool| tool["name"] == "fill_rect")
            .unwrap();
        assert_eq!(
            fill["inputSchema"]["properties"]["cell"]["required"],
            json!(["ch"])
        );
    }

    #[test]
    fn fill_rect_paints_the_requested_cells_as_one_edit() {
        let (_root, mut server) = server();
        server
            .call_tool(
                "fill_rect",
                &json!({
                    "x": 2,
                    "y": 3,
                    "width": 2,
                    "height": 2,
                    "cell": {"ch": "█", "fg": "ansi:12"}
                }),
            )
            .unwrap();
        for y in 3..5 {
            for x in 2..4 {
                let cell = server.document.canvas.get(x, y).unwrap();
                assert_eq!(cell.ch, '█');
                assert_eq!(cell.fg, Color::Ansi(12));
            }
        }
        server.history.undo(&mut server.document.canvas);
        assert_eq!(server.document.canvas.get(2, 3).unwrap().ch, ' ');
    }

    #[test]
    fn preview_returns_a_png_image_content_block() {
        let (_root, mut server) = server();
        let content = server.call_tool("render_png", &json!({})).unwrap();
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["mimeType"], "image/png");
        let bytes = STANDARD
            .decode(content[1]["data"].as_str().unwrap())
            .unwrap();
        let image = image::load_from_memory(&bytes).unwrap();
        assert_eq!((image.width(), image.height()), (80 * 9, 25 * 16));
    }
}
