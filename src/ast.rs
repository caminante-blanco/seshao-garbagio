use std::collections::BTreeMap;

/// Raw parsed S-expression from a `.seshao` file.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    List(Vec<Expr>),
    Str(String),
    /// `:-key` option/metadata key.
    Key(String),
    /// `:sym` explicit symbol expression or constant.
    Sym(String),
    /// Bare token (e.g., `heading`, `#`, `+`, `=`, `1`, `345456`, `2026-12-27`).
    Atom(String),
}

/// Typed scalar value used in metadata, attributes, and constructors.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Str(String),
    /// Numeric value from `(+ ...)`, stored as string to avoid float surprises.
    Number(String),
    /// Color hex from `(# ...)`, stored without leading `#`.
    Color(String),
    /// Date / timestamp from `(= ...)`.
    Date(String),
    Bool(bool),
    Sym(String),
}

impl Value {
    pub fn as_str_lossy(&self) -> String {
        match self {
            Value::Str(s) => s.clone(),
            Value::Number(n) => n.clone(),
            Value::Color(c) => format!("#{c}"),
            Value::Date(d) => d.clone(),
            Value::Bool(b) => b.to_string(),
            Value::Sym(s) => s.clone(),
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_u8_level(&self) -> Option<u8> {
        match self {
            Value::Number(n) => n.parse::<u8>().ok(),
            _ => None,
        }
    }
}

/// Expanded document returned by the evaluator for protocol renderers.
#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    pub metadata: BTreeMap<String, Value>,
    /// Top-level `(* :background)` color (hex without leading `#`), if bound at document root.
    pub page_background: Option<String>,
    /// Top-level `(* :foreground)` color (hex without leading `#`), if bound at document root.
    pub page_foreground: Option<String>,
    /// Top-level `(* :font)` family, if bound at document root.
    pub page_font: Option<String>,
    /// Top-level `(* :font-size)` size (in `rem` for HTML), if bound at document root.
    pub page_font_size: Option<String>,
    pub body: Vec<Node>,
}

impl Document {
    pub fn title(&self) -> Option<String> {
        self.metadata.get("title").map(Value::as_str_lossy)
    }
}

/// Core AST nodes matching the implementation surface in `SPEC.md`.
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Text(String),
    Group(Vec<Node>),
    Section {
        id: Option<String>,
        children: Vec<Node>,
    },
    Heading {
        level: u8,
        children: Vec<Node>,
    },
    Quote(Vec<Node>),
    Line,
    Italic(Vec<Node>),
    Bold(Vec<Node>),
    Strikethrough(Vec<Node>),
    Literal(Vec<Node>),
    LiteralBlock {
        lang: Option<String>,
        content: String,
    },
    Foreground {
        hex: String,
        children: Vec<Node>,
    },
    Background {
        hex: String,
        children: Vec<Node>,
    },
    Font {
        family: String,
        children: Vec<Node>,
    },
    FontSize {
        size: String,
        children: Vec<Node>,
    },
    UnorderedList(Vec<Node>),
    OrderedList(Vec<Node>),
    Table(Vec<TableRow>),
    Ref {
        uri: String,
        is_seshao: bool,
        with: Option<String>,
        inline: Option<bool>,
        children: Vec<Node>,
    },
    Image {
        uri: String,
        alt: String,
        inline: Option<bool>,
    },
    Note(Vec<Node>),
    CustomLogic {
        id: String,
        attrs: BTreeMap<String, Value>,
    },
    /// Unknown core forms remain representable so backends unwrap and render children.
    Unknown {
        name: String,
        children: Vec<Node>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableRow {
    pub header: bool,
    pub cells: Vec<Vec<Node>>,
}
