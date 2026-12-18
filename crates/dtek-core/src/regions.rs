/// A schedule-only regional supplier collected centrally from eos_ua or `OE_OUTAGE_DATA`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OeOutageRegion {
    pub region_id: &'static str,
    pub source_id: &'static str,
    pub display_name: &'static str,
    pub source_url: &'static str,
}

/// Central schedule feeds. Native Mykolaiv subscriptions keep their existing route.
pub const OE_OUTAGE_REGIONS: [OeOutageRegion; 18] = [
    OeOutageRegion {
        region_id: "cherkasy",
        source_id: "oe-cherkasy",
        display_name: "Черкаська обл.",
        source_url: "https://github.com/yaroslav2901/OE_OUTAGE_DATA/blob/main/data/Cherkasyoblenergo.json",
    },
    OeOutageRegion {
        region_id: "chernihiv",
        source_id: "oe-chernihiv",
        display_name: "Чернігівська обл.",
        source_url: "https://github.com/yaroslav2901/OE_OUTAGE_DATA/blob/main/data/Chernihivoblenergo.json",
    },
    OeOutageRegion {
        region_id: "kharkiv",
        source_id: "oe-kharkiv",
        display_name: "Харківська обл.",
        source_url: "https://github.com/yaroslav2901/OE_OUTAGE_DATA/blob/main/data/Kharkivoblenerho.json",
    },
    OeOutageRegion {
        region_id: "khmelnytskyi",
        source_id: "oe-khmelnytskyi",
        display_name: "Хмельницька обл.",
        source_url: "https://github.com/yaroslav2901/OE_OUTAGE_DATA/blob/main/data/Khmelnytskoblenerho.json",
    },
    OeOutageRegion {
        region_id: "lviv",
        source_id: "oe-lviv",
        display_name: "Львівська обл.",
        source_url: "https://github.com/yaroslav2901/OE_OUTAGE_DATA/blob/main/data/Lvivoblenerho.json",
    },
    OeOutageRegion {
        region_id: "poltava",
        source_id: "oe-poltava",
        display_name: "Полтавська обл.",
        source_url: "https://github.com/yaroslav2901/OE_OUTAGE_DATA/blob/main/data/Poltavaoblenergo.json",
    },
    OeOutageRegion {
        region_id: "ivano-frankivsk",
        source_id: "oe-ivano-frankivsk",
        display_name: "Івано-Франківська обл.",
        source_url: "https://github.com/yaroslav2901/OE_OUTAGE_DATA/blob/main/data/Prykarpattiaoblenerho.json",
    },
    OeOutageRegion {
        region_id: "rivne",
        source_id: "oe-rivne",
        display_name: "Рівненська обл.",
        source_url: "https://github.com/yaroslav2901/OE_OUTAGE_DATA/blob/main/data/Rivneoblenergo.json",
    },
    OeOutageRegion {
        region_id: "ternopil",
        source_id: "oe-ternopil",
        display_name: "Тернопільська обл.",
        source_url: "https://github.com/yaroslav2901/OE_OUTAGE_DATA/blob/main/data/Ternopiloblenerho.json",
    },
    OeOutageRegion {
        region_id: "zakarpattia",
        source_id: "oe-zakarpattia",
        display_name: "Закарпатська обл.",
        source_url: "https://github.com/yaroslav2901/OE_OUTAGE_DATA/blob/main/data/Zakarpattiaoblenerho.json",
    },
    OeOutageRegion {
        region_id: "zaporizhzhia",
        source_id: "oe-zaporizhzhia",
        display_name: "Запорізька обл.",
        source_url: "https://github.com/yaroslav2901/OE_OUTAGE_DATA/blob/main/data/Zaporizhzhiaoblenergo.json",
    },
    OeOutageRegion {
        region_id: "zhytomyr",
        source_id: "oe-zhytomyr",
        display_name: "Житомирська обл.",
        source_url: "https://github.com/yaroslav2901/OE_OUTAGE_DATA/blob/main/data/Zhytomyroblenergo.json",
    },
    OeOutageRegion {
        region_id: "vinnytsia",
        source_id: "eos-vinnytsia",
        display_name: "Вінницька обл.",
        source_url: "https://github.com/oldevnet/eos_ua/blob/main/data/Vinnytsiaoblenerho.json",
    },
    OeOutageRegion {
        region_id: "volyn",
        source_id: "eos-volyn",
        display_name: "Волинська обл.",
        source_url: "https://github.com/oldevnet/eos_ua/blob/main/data/Volynoblenerho.json",
    },
    OeOutageRegion {
        region_id: "kirovohrad",
        source_id: "eos-kirovohrad",
        display_name: "Кіровоградська обл.",
        source_url: "https://github.com/oldevnet/eos_ua/blob/main/data/Kirovohradoblenerho.json",
    },
    OeOutageRegion {
        region_id: "mykolaiv_eos",
        source_id: "eos-mykolaiv",
        display_name: "Миколаївська обл. (eos_ua)",
        source_url: "https://github.com/oldevnet/eos_ua/blob/main/data/Mykolaivoblenerho.json",
    },
    OeOutageRegion {
        region_id: "sumy",
        source_id: "eos-sumy",
        display_name: "Сумська обл.",
        source_url: "https://github.com/oldevnet/eos_ua/blob/main/data/Sumyoblenerho.json",
    },
    OeOutageRegion {
        region_id: "chernivtsi",
        source_id: "eos-chernivtsi",
        display_name: "Чернівецька обл.",
        source_url: "https://github.com/oldevnet/eos_ua/blob/main/data/Chernivtsioblenerho.json",
    },
];

/// Looks up a schedule-only region by its case-insensitive region identifier.
pub fn try_get_oe_region(region_id: Option<&str>) -> Option<&'static OeOutageRegion> {
    let trimmed = region_id?.trim();
    if trimmed.is_empty() {
        return None;
    }
    OE_OUTAGE_REGIONS
        .iter()
        .find(|region| region.region_id.eq_ignore_ascii_case(trimmed))
}

/// Returns `true` when `region_id` identifies a schedule-only region.
pub fn is_oe_region(region_id: Option<&str>) -> bool {
    try_get_oe_region(region_id).is_some()
}

/// Canonical keys for the twelve whole queues in the Chernivtsi feed.
#[must_use]
pub fn is_whole_queue(key: &str) -> bool {
    matches!(
        key.strip_prefix("GPV").map(str::as_bytes),
        Some([b'1'..=b'9'] | [b'1', b'0'..=b'2'])
    )
}

/// These operators keep retired queue numbers in the preset even after changing
/// their actual grid. An empty daily feed must not resurrect those numbers.
#[must_use]
pub fn needs_published_groups(source_id: &str) -> bool {
    matches!(source_id, "dtek-kyiv" | "dtek-dnipro")
}

/// Maps a worker region identifier to its central DTEK Data API `source_id`
/// (matching `DtekDataApiClient.SourceIdForRegion`).
pub fn source_id_for_region(region_id: &str) -> Option<&'static str> {
    match region_id.to_ascii_lowercase().as_str() {
        "kyiv" | "k" => Some("dtek-kyiv"),
        "kyiv_obl" => Some("dtek-kyiv-oblast"),
        "dnipro" => Some("dtek-dnipro"),
        "odesa" => Some("dtek-odesa"),
        "donetsk" => Some("dtek-donetsk"),
        _ => try_get_oe_region(Some(region_id)).map(|r| r.source_id),
    }
}

/// Maps a WebApp region identifier to its Data API `source_id` (includes `mykolaiv_obl` -> `mykolaiv`).
pub fn webapp_source_id_for_region(region_id: &str) -> Option<&'static str> {
    if region_id.eq_ignore_ascii_case("mykolaiv_obl") {
        return Some("mykolaiv");
    }
    source_id_for_region(region_id)
}

/// Returns `true` for regions with central Data API address-level collection
/// (`DtekDataApiClient.SupportsAddressCollection`).
pub fn supports_address_collection(region_id: Option<&str>) -> bool {
    let Some(id) = region_id else {
        return false;
    };
    matches!(
        id.to_ascii_lowercase().as_str(),
        "kyiv" | "k" | "kyiv_obl" | "dnipro" | "odesa" | "donetsk"
    )
}
