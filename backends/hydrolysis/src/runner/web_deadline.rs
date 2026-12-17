//! Wake-deadline planning for the browser runner.
//!
//! Translates the renderer's post-frame state and wake deadline (`advance_runtime`
//! / `renderer.next_wake_deadline`) into either an immediate
//! `requestAnimationFrame`, a `setTimeout` delay in milliseconds, or idle.

use crate::time::Instant;

/// How the browser runner should schedule its next tick after a frame finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebWakePlan {
    /// Post `requestAnimationFrame` for the next display refresh.
    ImmediateRaf,
    /// Park `requestAnimationFrame` and wake after the given millisecond delay.
    TimeoutMs(i32),
    /// No frame or timer is owed until an external event wakes the runner.
    Idle,
}

/// Millisecond delay until `deadline` from `now`, rounded up so `setTimeout`
/// never wakes ahead of `deadline` and spins on a sub-millisecond remainder.
#[must_use]
pub fn deadline_delay_ms(deadline: Instant, now: Instant) -> i32 {
    let remaining = deadline.saturating_duration_since(now);
    if remaining.is_zero() {
        return 0;
    }
    let whole_ms = remaining.as_millis();
    let has_sub_ms = u128::from(!remaining.subsec_nanos().is_multiple_of(1_000_000));
    i32::try_from(whole_ms.saturating_add(has_sub_ms)).unwrap_or(i32::MAX)
}

/// Decides how the browser runner schedules its next wake.
///
/// A hidden page schedules neither rAF nor a timeout: armed work and deadlines
/// survive for the restore frame posted when visibility returns.
#[must_use]
pub fn plan_web_wake(
    hidden: bool,
    needs_next_frame: bool,
    deadline: Option<Instant>,
    now: Instant,
) -> WebWakePlan {
    if hidden {
        return WebWakePlan::Idle;
    }
    if needs_next_frame {
        return WebWakePlan::ImmediateRaf;
    }
    deadline.map_or(WebWakePlan::Idle, |deadline| {
        WebWakePlan::TimeoutMs(deadline_delay_ms(deadline, now))
    })
}

#[cfg(test)]
mod tests {
    use core::time::Duration;

    use super::*;

    #[test]
    fn deadline_delay_rounds_up_sub_millisecond_remainders_and_clamps() {
        let now = Instant::now();
        assert_eq!(deadline_delay_ms(now, now), 0);
        assert_eq!(
            deadline_delay_ms(now + Duration::from_micros(1), now),
            1,
            "sub-millisecond remainder must round up to avoid firing early"
        );
        assert_eq!(
            deadline_delay_ms(now + Duration::from_millis(530), now),
            530
        );
        assert_eq!(
            deadline_delay_ms(
                now + Duration::from_millis(530) + Duration::from_micros(250),
                now
            ),
            531
        );
        // Deadlines past `now` clamp to 0.
        assert_eq!(deadline_delay_ms(now, now + Duration::from_millis(10)), 0);
    }

    #[test]
    fn plan_web_wake_prioritizes_hidden_then_raf_then_deadline() {
        let now = Instant::now();
        let deadline = Some(now + Duration::from_millis(530));

        assert_eq!(plan_web_wake(true, true, deadline, now), WebWakePlan::Idle);
        assert_eq!(plan_web_wake(true, false, deadline, now), WebWakePlan::Idle);
        assert_eq!(
            plan_web_wake(false, true, deadline, now),
            WebWakePlan::ImmediateRaf
        );
        assert_eq!(
            plan_web_wake(false, false, deadline, now),
            WebWakePlan::TimeoutMs(530)
        );
        assert_eq!(plan_web_wake(false, false, None, now), WebWakePlan::Idle);
    }
}
