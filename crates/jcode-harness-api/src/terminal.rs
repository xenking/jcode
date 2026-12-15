//! One interactive shell per explicitly enabled browser connection.
use serde::{Deserialize, Serialize};

pub const CAPABILITY: &str = "browser_terminal_v1";
pub const MAX_INPUT: usize = 4096;
pub const MAX_OUTPUT: usize = 16384;

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Open { cols: u16, rows: u16 },
    Read { id: u32 },
    Input { id: u32, data: String },
    Resize { id: u32, cols: u16, rows: u16 },
    Close { id: u32 },
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    Opened { id: u32 },
    Output { data: String },
    Written { bytes: usize },
    Resized,
    Closed,
}

impl std::fmt::Debug for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Output { data } => write!(f, "Output({} encoded bytes)", data.len()),
            Self::Opened { id } => write!(f, "Opened({id})"),
            Self::Written { bytes } => write!(f, "Written({bytes})"),
            Self::Resized => f.write_str("Resized"),
            Self::Closed => f.write_str("Closed"),
        }
    }
}
