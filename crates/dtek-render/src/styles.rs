/// Shared by the WebApp preview and the trusted CDP layout pass.
pub const SCHEDULE_FRAMES_JS: &str = include_str!("schedule-frames.js");

/// Low-specificity defaults shared by published custom images and their editor preview.
/// Mirrors `Shared/ScheduleHtmlRenderStyles.cs`.
pub const DEFAULT_CSS: &str = concat!(
    ":where(body){font-family:Arial,sans-serif}\n",
    ":where(.schedule-table){border-spacing:4px;width:100%;table-layout:fixed}:where(.schedule-table th){font-size:15px;padding:5px}\n",
    ":where(.schedule-table td){padding:0}:where(.schedule-slot){height:34px;border:1px solid #d7d8dd;border-radius:8px;display:flex;align-items:center;justify-content:center;background:#fff;color:#1d2129}\n",
    ":where(.schedule-grid){display:grid;grid-template-columns:repeat(4,minmax(0,1fr));gap:12px}:where(.schedule-grid .schedule-slot){height:70px}\n",
    ":where(.schedule-time){display:flex;width:100%;justify-content:center;font-size:15px;line-height:1;font-variant-numeric:tabular-nums}:where(.schedule-grid .schedule-time){font-size:24px}\n",
    ":where(.schedule-time-half-left,.schedule-time-half-right){width:50%}:where(.schedule-time-half-left){text-align:right}:where(.schedule-time-half-right){text-align:left}\n",
    ":where(.schedule-state-no){background:#182a4a;color:#fff}:where(.schedule-state-maybe){background:#d4d6db}:where(.schedule-state-unknown){background:#f1f2f4;color:#7c828f;border-style:dashed}\n",
    ":where(.schedule-state-first){background:linear-gradient(90deg,#182a4a 0 50%,#fff 50% 100%)}:where(.schedule-state-second){background:linear-gradient(90deg,#fff 0 50%,#182a4a 50% 100%)}\n",
    ":where(.schedule-state-mfirst){background:linear-gradient(90deg,#d4d6db 0 50%,#fff 50% 100%)}:where(.schedule-state-msecond){background:linear-gradient(90deg,#fff 0 50%,#d4d6db 50% 100%)}\n",
    ":where(.schedule-state-nmfirst){background:linear-gradient(90deg,#182a4a 0 50%,#d4d6db 50% 100%)}:where(.schedule-state-nmsecond){background:linear-gradient(90deg,#d4d6db 0 50%,#182a4a 50% 100%)}\n",
    ":where(.schedule-state-first .schedule-time-half-left,.schedule-state-second .schedule-time-half-right,.schedule-state-nmfirst .schedule-time-half-left,.schedule-state-nmsecond .schedule-time-half-right){color:#fff}\n",
    ":where(body[data-schedule-layout=standard] .schedule-table th){font-size:11px;padding:2px}:where(body[data-schedule-layout=standard] .schedule-table .schedule-time){font-size:10px}\n",
    ":where(.schedule-icon){display:none;width:18px;height:18px;flex:none;overflow:hidden}:where(.schedule-group-prefix){display:none}\n",
    ":where(.schedule-icon-yes,.schedule-icon-tone-yes){color:#f2b200}:where(.schedule-icon-maybe,.schedule-icon-tone-maybe){color:#9ea3a9}:where(.schedule-icon-tone-no){color:#111111}\n",
    ":where(.schedule-legend-icon){display:inline-block;width:20px;height:20px;flex:none;overflow:hidden;vertical-align:middle}\n",
    ":where(.schedule-weekdays){display:grid;grid-template-columns:repeat(7,minmax(0,1fr));gap:6px;text-align:center}:where(.schedule-weekday.is-active){font-weight:700}\n",
    ":where(.schedule-interval-table){border-collapse:collapse;border-spacing:0;width:auto}:where(.schedule-interval-table td){width:15px;height:34px;padding:0}\n",
    ":where(.schedule-interval-table .schedule-hour){width:30px;min-width:30px;font-size:11px;padding:2px}:where(.schedule-interval-time){display:block;width:0;min-width:100%;overflow:hidden}:where(.schedule-interval){text-align:center;white-space:nowrap;overflow:hidden;font-weight:700;font-size:12px;font-variant-numeric:tabular-nums}\n",
    ":where(.schedule-interval.is-small,.schedule-interval-time.is-small){font-size:10px}:where(.schedule-interval.is-tiny,.schedule-interval-time.is-tiny){font-size:9px;letter-spacing:-0.2px}:where(.schedule-interval-gap.schedule-state-yes){background:#ffffff}\n",
    ":where(.schedule-interval-body){display:grid;height:100%;align-items:center}:where(.schedule-interval-part){grid-row:1;align-self:stretch}\n",
    ":where(.schedule-interval-body .schedule-interval-time){grid-row:1}\n",
    // The DTEK layout puts the legend and ranges next to the grid in the DOM.
    // Give them their own full rows, including on previously saved designs.
    ".day-row:has(> .day-label){flex-wrap:wrap}.day-row>.schedule-change-legend,.day-row>.delta-row{flex:0 0 100%;min-width:0}\n",
    ".day-row>.schedule-change-legend{border-top:1px solid #dce1e8;margin-top:0;padding:12px 14px}.day-row>.delta-row{padding:4px 14px 9px}.day-row>.delta-row:has(+.day-label){padding-bottom:14px}\n",
    ".day-row>.schedule-grid~.day-label{display:flex;flex-direction:column;flex:none;order:-1;width:170px;border-right:1px solid #c4c8ce}\n",
    ".day-row>.schedule-grid .schedule-slot{--schedule-change-top:83px}\n",
    ":where(:root){--schedule-change-added:#f97316;--schedule-change-removed:#16a34a;--schedule-change-changed:#7c3aed;--schedule-change-line-style:solid;--schedule-change-line-width:3px;--schedule-change-stripe:0px;--schedule-change-added-opacity:40%;--schedule-change-removed-opacity:22%;--schedule-change-changed-opacity:30%}\n",
    ":where(.schedule-change-added){--schedule-change-color:var(--schedule-change-added);--schedule-change-opacity:var(--schedule-change-added-opacity)}\n",
    ":where(.schedule-change-removed){--schedule-change-color:var(--schedule-change-removed);--schedule-change-opacity:var(--schedule-change-removed-opacity)}\n",
    ":where(.schedule-change-changed){--schedule-change-color:var(--schedule-change-changed);--schedule-change-opacity:var(--schedule-change-changed-opacity)}\n",
    ":where(.schedule-change-added,.schedule-change-removed,.schedule-change-changed):where(:not(.radial-segment)){position:relative;isolation:isolate;}\n",
    ":where(.schedule-change-added,.schedule-change-removed,.schedule-change-changed):where(:not(.radial-segment))::before{content:\"\";position:absolute;inset:var(--schedule-change-top,0) 0 0;z-index:-1;border-radius:inherit;pointer-events:none;border:calc(var(--schedule-change-frame,0) * var(--schedule-change-line-width)) var(--schedule-change-line-style) var(--schedule-change-color);border-bottom:var(--schedule-change-line-width) var(--schedule-change-line-style) var(--schedule-change-color);background-image:repeating-linear-gradient(135deg,color-mix(in srgb,var(--schedule-change-color) var(--schedule-change-opacity),transparent) 0 var(--schedule-change-stripe),transparent 0 8px)}\n",
    ":where(.schedule-change-half){position:relative;isolation:isolate}\n",
    ":where(.schedule-change-half)::before,:where(.schedule-change-half)::after{position:absolute;top:var(--schedule-change-top,0);bottom:0;z-index:-1;pointer-events:none;border:calc(var(--schedule-change-frame,0) * var(--schedule-change-line-width)) var(--schedule-change-line-style) var(--schedule-change-color);border-bottom:var(--schedule-change-line-width) var(--schedule-change-line-style) var(--schedule-change-color);background-image:repeating-linear-gradient(135deg,color-mix(in srgb,var(--schedule-change-color) var(--schedule-change-opacity),transparent) 0 var(--schedule-change-stripe),transparent 0 8px)}\n",
    ":where(.schedule-change-half)::before{left:0;right:50%;border-radius:inherit;border-top-right-radius:0;border-bottom-right-radius:0}:where(.schedule-change-half)::after{left:50%;right:0;border-radius:inherit;border-top-left-radius:0;border-bottom-left-radius:0}\n",
    ":where(.schedule-change-first-added)::before,:where(.schedule-change-second-added)::after{content:\"\";--schedule-change-color:var(--schedule-change-added);--schedule-change-opacity:var(--schedule-change-added-opacity)}\n",
    ":where(.schedule-change-first-removed)::before,:where(.schedule-change-second-removed)::after{content:\"\";--schedule-change-color:var(--schedule-change-removed);--schedule-change-opacity:var(--schedule-change-removed-opacity)}\n",
    ":where(.schedule-change-first-changed)::before,:where(.schedule-change-second-changed)::after{content:\"\";--schedule-change-color:var(--schedule-change-changed);--schedule-change-opacity:var(--schedule-change-changed-opacity)}\n",
    ":where(.radial-segment.schedule-change-added,.radial-segment.schedule-change-removed,.radial-segment.schedule-change-changed){stroke:var(--schedule-change-color);stroke-width:var(--schedule-change-radial-line-width,var(--schedule-change-line-width));stroke-dasharray:var(--schedule-change-radial-dasharray,none)}\n",
    ":where(.schedule-radial + .schedule-change-legend .schedule-change-swatch)::before{content:none}\n",
    ":where(.schedule-change-legend){display:flex;flex-wrap:wrap;align-items:center;gap:8px 16px;margin-top:4px;padding:8px 10px;font-size:17px;color:inherit}\n",
    ":where(.schedule-change-title){font-weight:700}:where(.schedule-change-key){display:inline-flex;align-items:center;gap:6px}\n",
    ".delta-row{display:flex;flex-wrap:wrap;gap:5px 22px;align-items:baseline;padding:4px 10px;font-size:18px}\n",
    ".delta-time{white-space:nowrap;font-variant-numeric:tabular-nums;font-weight:600;border-bottom:3px solid var(--delta-color)}\n",
    ".delta-added{--delta-color:var(--schedule-change-added)}.delta-removed{--delta-color:var(--schedule-change-removed)}.delta-changed{--delta-color:var(--schedule-change-changed)}\n",
    ":where(.schedule-change-swatch){display:inline-block;width:24px;height:14px;border-radius:3px;background-color:#ffffff}"
);
