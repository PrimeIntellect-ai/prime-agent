#[must_use]
pub fn is_valid_threshold_percent(percent: f64) -> bool {
    percent.is_finite() && (1.0..=100.0).contains(&percent)
}
