//! The battery rule (Chris, 2026-12-11): at 20% everything but new names
//! stops; it starts again only above 35%, plugged in or not. In between it
//! stays as it was, so it can't flick on and off.

pub const STOP_AT: f64 = 20.0;
pub const START_ABOVE: f64 = 35.0;

/// Whether the background lane stays stopped, given the last answer and the
/// charge now. `None`: no battery, which never stops it.
pub fn stopped(was: bool, percent: Option<f64>) -> bool {
    match percent {
        None => false,
        Some(p) if p <= STOP_AT => true,
        Some(p) if p > START_ABOVE => false,
        Some(_) => was,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rule() {
        assert!(!stopped(false, Some(21.0)));
        assert!(stopped(false, Some(20.0)));
        assert!(stopped(true, Some(25.0)), "charging past 20 isn't enough");
        assert!(stopped(true, Some(35.0)));
        assert!(!stopped(true, Some(36.0)));
        assert!(!stopped(false, Some(30.0)), "a login at 30 with nothing remembered runs");
        assert!(stopped(true, Some(15.0)));
        assert!(!stopped(true, None), "no battery never stops");
    }
}
