//! Finds texts about the same thing without a model, by the words they share.
use std::collections::{HashMap, HashSet};

const COMMON: &[&str] = &["a", "an", "and", "are", "as", "at", "be", "by", "can", "did", "do", "does", "for", "from", "has", "have", "how", "i", "in", "is", "it", "its", "me", "my", "of", "on", "or", "s", "that", "the", "their", "they", "this", "to", "user", "was", "what", "when", "which", "who", "will", "with", "you", "your"];

/// Words in a simple base form, so "orders" and "ordered" both match "order".
fn words(s: &str) -> Vec<String> {
    let mut spaced = String::new();
    let mut last = ' ';
    for c in s.chars() {
        // Tool names such as getWeather hold two words.
        if c.is_uppercase() && last.is_lowercase() { spaced.push(' ') }
        spaced.push(if c.is_alphanumeric() { c } else { ' ' });
        last = c;
    }
    spaced.to_lowercase().split_whitespace().filter(|w| !COMMON.contains(w)).map(|w| {
        for (end, put) in [("ies", "y"), ("ing", ""), ("ed", ""), ("es", ""), ("s", ""), ("e", "")] {
            if let Some(b) = w.strip_suffix(end) && b.chars().count() >= 3 && !(end == "s" && b.ends_with('s')) { return format!("{b}{put}") }
        }
        w.to_string()
    }).collect()
}

/// How alike the query and each text are, from 0 to 1. Rare words count for more.
pub fn scores(query: &str, texts: &[String]) -> Vec<f64> {
    let bags: Vec<Vec<String>> = texts.iter().map(|t| words(t)).collect();
    let mut seen: HashMap<&str, f64> = HashMap::new();
    for b in &bags { for w in b.iter().map(String::as_str).collect::<HashSet<_>>() { *seen.entry(w).or_default() += 1.0 } }
    let weight = |w: &str| ((texts.len() as f64 + 1.0) / (seen.get(w).unwrap_or(&0.0) + 0.5)).ln_1p();
    let asked: HashSet<String> = words(query).into_iter().collect();
    let size = |b: &HashSet<&str>| b.iter().map(|w| weight(w).powi(2)).sum::<f64>().sqrt();
    let q: HashSet<&str> = asked.iter().map(String::as_str).collect();
    bags.iter().map(|b| {
        let b: HashSet<&str> = b.iter().map(String::as_str).collect();
        // Words that begin alike count for half.
        let shared: f64 = q.iter().map(|w| if b.contains(w) { weight(w).powi(2) } else if w.len() >= 5 && b.iter().any(|x| x.len() >= 5 && x.as_bytes()[..5] == w.as_bytes()[..5]) { weight(w).powi(2) / 2.0 } else { 0.0 }).sum();
        let both = size(&q) * size(&b);
        if both == 0.0 { 0.0 } else { (shared / both).min(1.0) }
    }).collect()
}

pub fn cosine(a: &[f64], b: &[f64]) -> f64 {
    let dot = |x: &[f64], y: &[f64]| x.iter().zip(y).map(|(x, y)| x * y).sum::<f64>();
    let n = (dot(a, a) * dot(b, b)).sqrt();
    if n == 0.0 { 0.0 } else { (dot(a, b) / n).clamp(0.0, 1.0) }
}

#[cfg(test)]
mod tests {
    #[test]
    fn finds_the_right_one() {
        let t: Vec<String> = ["The user likes window seats on flights", "The user is allergic to peanuts", "getWeather: weather forecast of a city"].map(String::from).into();
        let best = |q: &str| { let s = super::scores(q, &t); (0..3).max_by(|a, b| s[*a].total_cmp(&s[*b])).unwrap() };
        assert_eq!((best("which seat does she like when flying?"), best("any allergies"), best("forecasts for Paris")), (0, 1, 2));
        assert_eq!(super::scores("", &t), [0.0; 3]);
    }
}
