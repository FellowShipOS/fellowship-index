//! What counts as a match: every word typed, in the name, case aside. The same
//! rule as Strider's own search (`search.rs`), so both find the same files.

pub fn words(query: &str) -> Vec<String> {
    query.split_whitespace().map(str::to_lowercase).collect()
}

pub fn matches(name: &str, words: &[String]) -> bool {
    let name = name.to_lowercase();
    !words.is_empty() && words.iter().all(|w| name.contains(w.as_str()))
}

/// Hidden, as Strider has it: a dot in front or a tilde at the end.
pub fn hidden(name: &[u8]) -> bool {
    name.starts_with(b".") || name.ends_with(b"~")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_word() {
        let w = words("Tax 2024");
        assert!(matches("tax-return-2024.pdf", &w));
        assert!(matches("2024 TAX.ods", &w));
        assert!(!matches("tax-return-2023.pdf", &w));
        assert!(!matches("x", &words("  ")));
        assert!(matches("ÉTÉ photos", &words("été")));
    }
}
