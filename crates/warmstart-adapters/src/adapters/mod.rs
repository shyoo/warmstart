//! Concrete adapters. Vendor differences live here and only here.

pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod external;
pub mod local_llm;
pub mod muse;

pub(crate) fn s(v: &str) -> String {
    v.to_string()
}

pub(crate) fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}
