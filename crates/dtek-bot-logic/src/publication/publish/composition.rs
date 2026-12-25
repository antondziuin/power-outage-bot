use crate::publication::flow::prepend_schedule_update_banner_with_group;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use dtek_core::display::{ScheduleCaptionBuilder, ScheduleNotificationTimeHelper};
use dtek_core::models::ChannelSubscriptionState;
use serde_json::Value;

/// One changed planned interval can be described without implying that a
/// possible outage has been confirmed or that the whole day was cancelled.
fn interval_change_line(old: &str, new: &str) -> Option<String> {
    fn intervals(summary: &str) -> Option<Vec<&str>> {
        let raw = summary.strip_prefix("відключення: ")?;
        let intervals: Vec<_> = raw.split(", ").collect();
        intervals
            .iter()
            .all(|slot| {
                slot.len() == 11
                    && slot.bytes().enumerate().all(|(i, b)| match i {
                        2 | 8 => b == b':',
                        5 => b == b'-',
                        _ => b.is_ascii_digit(),
                    })
            })
            .then_some(intervals)
    }
    let before = intervals(old)?;
    let after = intervals(new)?;
    let removed = before
        .iter()
        .filter(|t| !after.contains(t))
        .collect::<Vec<_>>();
    let added = after
        .iter()
        .filter(|t| !before.contains(t))
        .collect::<Vec<_>>();
    match (&removed[..], &added[..]) {
        ([was], [now]) if was[5..] == now[5..] => Some(format!(
            "Початок відключення о {} замість {}.",
            &now[..5],
            &was[..5]
        )),
        ([was], [now]) if was[..5] == now[..5] => Some(format!(
            "Планове завершення о {} замість {}.",
            &now[6..],
            &was[6..]
        )),
        ([was], [now]) => Some(format!("Було {was} → стало {now}.")),
        ([], [now]) => Some(format!("Додано відключення {now}.")),
        ([was], []) => Some(format!("Прибрано інтервал {was}.")),
        _ => None,
    }
}

pub(super) const TEXT_FALLBACK_FRAME: &str = "text|";

/// Inputs captured before reserving a send. Formatting never mutates the subscription.
pub(super) struct PersonalCaption<'a> {
    pub(super) subscription: &'a ChannelSubscriptionState,
    pub(super) schedule_root: &'a Value,
    pub(super) publication_group_key: &'a str,
    pub(super) day_epoch: i64,
    pub(super) resolved_publish_day_label: Option<&'a str>,
    pub(super) outage_info_for_caption: Option<&'a str>,
    pub(super) tz: Tz,
    pub(super) now_utc: DateTime<Utc>,
    pub(super) base_caption: &'a str,
    pub(super) text_fallback: bool,
    pub(super) show_update_banner: bool,
    pub(super) published_group_changed: bool,
    pub(super) frame_prev_group: Option<&'a str>,
    pub(super) current_group_key: Option<&'a str>,
    pub(super) confirmed: bool,
    pub(super) day_schedule_changed: bool,
    pub(super) previous_summary_norm: &'a str,
    pub(super) current_summary_norm: &'a str,
}
pub(super) fn personal_caption(input: PersonalCaption<'_>) -> String {
    let PersonalCaption {
        subscription,
        schedule_root,
        publication_group_key,
        day_epoch,
        resolved_publish_day_label,
        outage_info_for_caption,
        tz,
        now_utc,
        base_caption,
        text_fallback,
        show_update_banner,
        published_group_changed,
        frame_prev_group,
        current_group_key,
        confirmed,
        day_schedule_changed,
        previous_summary_norm,
        current_summary_norm,
    } = input;
    let caption = if text_fallback {
        let mut appearance = subscription
            .post_appearance_settings
            .clone()
            .unwrap_or_default();
        appearance.show_outage_times_lines = true;
        appearance.show_date_line = true;
        ScheduleCaptionBuilder::build_for_publication(
            schedule_root,
            publication_group_key,
            day_epoch,
            resolved_publish_day_label,
            &crate::publication::public_address_label(subscription),
            subscription.group_label.as_deref(),
            outage_info_for_caption,
            tz,
            Some(&appearance),
            subscription.is_group_only(),
        )
        .caption
    } else if show_update_banner {
        prepend_schedule_update_banner_with_group(
            base_caption,
            day_epoch,
            tz,
            now_utc,
            published_group_changed,
            frame_prev_group,
            current_group_key,
        )
    } else {
        base_caption.to_owned()
    };

    if confirmed
        && day_schedule_changed
        && !published_group_changed
        && subscription
            .post_appearance_settings
            .as_ref()
            .is_none_or(|s| s.show_outage_times_lines)
    {
        ScheduleNotificationTimeHelper::describe_interval_shift(
            previous_summary_norm,
            current_summary_norm,
            day_epoch,
            now_utc,
            tz,
        )
        .or_else(|| interval_change_line(previous_summary_norm, current_summary_norm))
        .map(|line| format!("{line}\n{caption}"))
        .filter(|text| text.encode_utf16().count() <= 1024)
        .unwrap_or(caption)
    } else {
        caption
    }
}

#[cfg(test)]
mod change_line_tests {
    use super::interval_change_line;
    #[test]
    fn describes_only_clear_interval_differences() {
        let before = "відключення: 09:00-11:30, 18:30-20:00";
        let after = "відключення: 09:00-11:30, 18:00-20:00";
        assert_eq!(
            interval_change_line(before, after).as_deref(),
            Some("Початок відключення о 18:00 замість 18:30.")
        );
        assert!(interval_change_line(before, "можливі: 18:00-20:00").is_none());
        assert!(interval_change_line("неповний графік", after).is_none());
        assert!(interval_change_line(before, before).is_none());
    }
}
