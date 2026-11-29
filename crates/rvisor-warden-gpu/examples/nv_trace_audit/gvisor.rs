//! gVisor nvproxy's allow tables for one driver version, read from a TSV
//! (`table value symbol handler capabilities`), to tell which of the proxy's denials
//! gVisor would have allowed.

use std::collections::BTreeMap;

pub struct Gvisor {
    pub source: String,
    rows: BTreeMap<(String, u64), (String, String)>,
}

/// What gVisor does with one call.
pub enum Verdict<'a> {
    Allows(&'a str),
    /// Symbol and capabilities when the table has the call under capabilities we do not grant.
    Denies(Option<(&'a str, &'a str)>),
}

fn number(text: &str) -> Option<u64> {
    match text.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

impl Gvisor {
    pub fn parse(source: &str, text: &str) -> Result<Self, String> {
        let mut rows = BTreeMap::new();
        for (i, line) in text.lines().enumerate() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let f: Vec<&str> = line.split('\t').collect();
            let [table, value, symbol, _, caps] = f[..] else {
                return Err(format!("{source}:{}: want 5 tab-separated fields", i + 1));
            };
            let value = number(value).ok_or(format!("{source}:{}: bad value", i + 1))?;
            rows.insert(
                (table.to_string(), value),
                (symbol.to_string(), caps.to_string()),
            );
        }
        Ok(Self {
            source: source.to_string(),
            rows,
        })
    }

    /// `table` is `frontend`, `control`, `alloc`, `alloc_memory`, `vid_heap` or `uvm`.
    pub fn verdict(&self, table: &str, value: u64) -> Verdict<'_> {
        // frontend.go rmControl forwards these before it looks at the table.
        if table == "control" && value & 0x8000 != 0 {
            return Verdict::Allows("legacy GSS control (any cmd & 0x8000)");
        }
        if table == "control" && value >> 16 == 0x2081 {
            return Verdict::Allows("NV2081_BINAPI control (any cmd of class 0x2081)");
        }
        match self.rows.get(&(table.to_string(), value)) {
            Some((symbol, caps))
                if caps
                    .split('|')
                    .any(|c| matches!(c, "compute" | "utility" | "all")) =>
            {
                Verdict::Allows(symbol)
            }
            Some((symbol, caps)) => Verdict::Denies(Some((symbol, caps))),
            None => Verdict::Denies(None),
        }
    }
}

/// What gVisor returns when it refuses a call of this table (frontend.go, uvm.go).
pub fn refusal(table: &str) -> &'static str {
    match table {
        "control" => "status NV_ERR_NOT_SUPPORTED",
        "alloc" => "status NV_ERR_INVALID_CLASS",
        _ => "EINVAL",
    }
}
