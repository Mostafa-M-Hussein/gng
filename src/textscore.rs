/// Case-insensitive token-overlap score, tokens len() > 2. 0.0 if the query
/// has no scorable tokens. Shared by code_memory's local-store fallback and
/// Ganglion's book recall — one scoring behavior, one place to tune it.
pub fn keyword_score(text: &str, query: &str) -> f32 {
    let text_l = text.to_lowercase();
    let query_l = query.to_lowercase();
    let q_tokens: Vec<&str> = query_l
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() > 2)
        .collect();
    if q_tokens.is_empty() {
        return 0.0;
    }
    let hits = q_tokens.iter().filter(|t| text_l.contains(*t)).count();
    hits as f32 / q_tokens.len() as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyword_score_normalizes() {
        assert!(keyword_score("alpha bravo", "alpha") > 0.0);
        assert!((keyword_score("alpha bravo", "alpha bravo") - 1.0).abs() < 1e-6);
        assert_eq!(keyword_score("", ""), 0.0);
    }

    #[test]
    fn keyword_score_orders_correctly() {
        let a = keyword_score("nothing matches here", "alpha bravo");
        let b = keyword_score("alpha is one", "alpha bravo");
        let c = keyword_score("alpha bravo charlie", "alpha bravo");
        assert!(b > a);
        assert!(c > b);
        assert!((c - 1.0).abs() < 1e-6);
    }
}
