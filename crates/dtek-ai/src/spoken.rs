//! Parse utterances by their slots. A house, group and date are different
//! kinds of numbers. Never use an unlabelled ordinal in a street as a queue.
use crate::regex_util::StaticRegex;
use std::sync::LazyLock;

fn integer(word: &str) -> Option<u16> {
    let word = word.trim_matches(|c: char| !c.is_alphanumeric());
    let word = word
        .strip_suffix("-я")
        .or_else(|| word.strip_suffix("-а"))
        .or_else(|| word.strip_suffix("-й"))
        .unwrap_or(word);
    if !word.is_empty()
        && word.len() <= 5
        && !word.starts_with('0')
        && word.bytes().all(|c| c.is_ascii_digit())
    {
        return word.parse().ok();
    }
    let compact = word.replace(['’', 'ʼ', '\''], "");
    Some(match compact.as_str() {
        "один" | "одін" | "одна" | "одну" | "перша" | "першу" | "першій" | "перший" | "первая"
        | "первую" | "первый" => 1,
        "два" | "дві" | "две" | "друга" | "другу" | "другій" | "другий" | "вторая" | "вторую"
        | "второй" => 2,
        "три" | "третя" | "третю" | "третій" | "третья" | "третью" | "третий" => {
            3
        }
        "чотири" | "четыре" | "четверта" | "четверту" | "четвертій" | "четвертий" | "четвертая"
        | "четвёртая" => 4,
        "пять" | "пята" | "пяту" | "пятій" | "пятий" | "пятая" => 5,
        "шість" | "шесть" | "шоста" | "шосту" | "шостій" | "шостий" | "шестая" => {
            6
        }
        "сім" | "семь" | "сьома" | "сьому" | "сьомій" | "сьомий" | "седьмая" => {
            7
        }
        "вісім" | "восемь" | "восьма" | "восьму" | "восьмій" | "восьмий" | "восьмая" => {
            8
        }
        "девять" | "девята" | "девяту" | "девятій" | "девятий" | "девятая" => {
            9
        }
        "десять" | "десята" | "десяту" | "десятий" | "десятая" => {
            10
        }
        "одинадцять" | "одинадцята" | "одинадцяту" | "одиннадцать" | "одиннадцатая" => {
            11
        }
        "дванадцять" | "дванадцята" | "дванадцяту" | "двенадцать" | "двенадцатая" => {
            12
        }
        "тринадцять" | "тринадцята" | "тринадцяту" | "тринадцать" => {
            13
        }
        "чотирнадцять" | "чотирнадцята" | "четырнадцать" => 14,
        "пятнадцять" | "пятнадцята" | "пятнадцать" => 15,
        "шістнадцять" | "шістнадцята" | "шестнадцать" => 16,
        "сімнадцять" | "сімнадцята" | "семнадцать" => 17,
        "вісімнадцять" | "вісімнадцята" | "восемнадцать" => 18,
        "девятнадцять" | "девятнадцята" | "девятнадцать" => 19,
        "двадцять" | "двадцята" | "двадцать" => 20,
        "тридцять" | "тридцята" | "тридцать" => 30,
        "сорок" | "сорокова" => 40,
        "пятдесят" | "пятдесята" | "пятьдесят" => 50,
        "шістдесят" | "шістдесята" | "шестьдесят" => 60,
        "сімдесят" | "семьдесят" => 70,
        "вісімдесят" | "восемьдесят" => 80,
        "девяносто" => 90,
        "сто" => 100,
        _ => return None,
    })
}

fn number(words: &[&str]) -> Option<u16> {
    match words {
        [one] => integer(one),
        [a, b] if !a.starts_with(char::is_numeric) => {
            let (x, y) = (integer(a)?, integer(b)?);
            (x >= 20 && x % 10 == 0 && y < 10).then_some(x + y)
        }
        _ => None,
    }
}

fn queue_number(words: &[&str]) -> Option<String> {
    if let [whole] = words {
        if let Some((a, b)) = whole.split_once(['.', ',']) {
            if a.len() <= 2
                && b.len() <= 2
                && a.bytes().all(|x| x.is_ascii_digit())
                && b.bytes().all(|x| x.is_ascii_digit())
            {
                return Some(format!("{}.{}", integer(a)?, integer(b)?));
            }
            return None;
        }
    }
    if let [a, "крапка" | "точка" | "кома", b] = words {
        let (a, b) = (integer(a)?, integer(b)?);
        return (a <= 99 && b <= 99).then(|| format!("{a}.{b}"));
    }
    number(words).filter(|v| *v <= 99).map(|v| v.to_string())
}

pub(crate) fn queue(text: &str) -> Option<String> {
    parse_queue(text, false)
}

/// Only a self-contained queue correction can inherit a previous location.
/// Unknown location words require a real location lookup.
pub(crate) fn queue_only(text: &str) -> Option<String> {
    parse_queue(text, true)
}

fn parse_queue(text: &str, standalone: bool) -> Option<String> {
    let lower = text.to_lowercase().replace(['№', ':'], " ");
    let words: Vec<_> = lower
        .split_whitespace()
        .map(|s| s.trim_matches(|ch: char| !ch.is_alphanumeric()))
        .filter(|s| !s.is_empty())
        .collect();
    let mut result = None;
    for (i, w) in words.iter().enumerate() {
        if !matches!(
            *w,
            "група"
                | "групу"
                | "групи"
                | "групі"
                | "групою"
                | "группа"
                | "группу"
                | "группы"
                | "группе"
                | "черга"
                | "чергу"
                | "черзі"
                | "черги"
                | "чергою"
                | "очередь"
                | "очереди"
                | "group"
        ) {
            continue;
        }
        let mut after = i + 1;
        if words.get(after) == Some(&"номер") {
            after += 1;
        }
        for len in (1..=3).rev() {
            for start in [i.checked_sub(len), Some(after)].into_iter().flatten() {
                let Some(part) = words.get(start..start + len) else {
                    continue;
                };
                let Some(group) = queue_number(part) else {
                    continue;
                };
                if standalone
                    && words.iter().enumerate().any(|(j, w)| {
                        j != i
                            && !(start..start + len).contains(&j)
                            && !matches!(
                                *w,
                                "а" | "ні"
                                    | "нет"
                                    | "ну"
                                    | "тепер"
                                    | "теперь"
                                    | "номер"
                                    | "додай"
                                    | "добавь"
                                    | "підключи"
                                    | "подключи"
                                    | "мені"
                                    | "мне"
                                    | "покажи"
                                    | "дай"
                                    | "графік"
                                    | "график"
                                    | "на"
                                    | "сьогодні"
                                    | "завтра"
                                    | "сегодня"
                            )
                    })
                {
                    continue;
                }
                if words.iter().enumerate().any(|(j, w)| {
                    !(start..start + len).contains(&j)
                        && !(w.ends_with("-я")
                            && matches!(words.get(j + 1), Some(&"вулиця" | &"вулиці" | &"улица")))
                        && (w.chars().any(|c| c.is_ascii_digit()) || integer(w).is_some())
                }) {
                    continue;
                }
                if result.as_ref().is_some_and(|n| n != &group) {
                    return None;
                }
                result = Some(group);
            }
        }
    }
    result
}

// An explicit source wins over the previous address. Multiple regions are
// ambiguous; never select one by the order of aliases in the table.
pub(crate) fn source(text: &str) -> Option<&'static str> {
    static REGIONS: LazyLock<Vec<(&str, StaticRegex)>> = LazyLock::new(|| {
        [
        ("dtek-kyiv",r"київ|києв[іуа]|киев[еуа]?"),
        ("dtek-kyiv-oblast",r"київськ\p{L}* обл\p{L}*|киевск\p{L}* обл\p{L}*|бровари|бориспіль|буча|ірпінь"),
        ("dtek-dnipro",r"дніпр[оіау]|днепр[еау]?|дніпропетровськ\p{L}* обл\p{L}*|днепропетровск\p{L}* обл\p{L}*|кривий (?:ріг|рок)|кривому розі|кривого рогу|кривой рог|кривом роге|павлоград[іу]?|нікополь"),
        ("dtek-odesa",r"одес[аіуи]|одесс[аеуы]|одеськ\p{L}* обл\p{L}*|одесск\p{L}* обл\p{L}*"),
        ("mykolaiv",r"миколаїв[іуа]?|николаев[еау]?|миколаївськ\p{L}* обл\p{L}*"),
        ("dtek-donetsk",r"донецьк\p{L}* обл\p{L}*|донецк\p{L}* обл\p{L}*"),
    ].into_iter().map(|(id,alias)|(id,StaticRegex::new(&format!(r"(?i)\b(?:{alias})\b")))).collect()
    });
    let mut ids = REGIONS
        .iter()
        .filter(|(_, re)| re.is_match(text))
        .map(|(id, _)| *id);
    let first = ids.next()?;
    ids.next().is_none().then_some(first)
}

pub(crate) fn house(text: &str) -> Option<String> {
    static PREFIX: LazyLock<StaticRegex> = LazyLock::new(|| {
        StaticRegex::new(
            r"(?i)(?:^|\s)(?:(?:будинок|будинку|дім|дом|буд\.?)\s+(?:номер\s+)?|номер\s+|№\s*)",
        )
    });
    let lower = text
        .trim_matches(|c: char| !c.is_alphanumeric() && c != '№')
        .to_lowercase();
    let raw = if let Some(m) = PREFIX.captures(&lower).and_then(|c| c.get(0)) {
        let before = &lower[..m.start()];
        if !before.split_whitespace().all(|w| {
            matches!(
                w.trim_matches(|c: char| !c.is_alphabetic()),
                "ну" | "а"
                    | "як"
                    | "как"
                    | "це"
                    | "это"
                    | "немає"
                    | "нема"
                    | "нет"
                    | "ні"
                    | "не"
                    | "там"
                    | "кажу"
                    | "же"
                    | "я"
                    | "вже"
                    | "ось"
                    | "то"
            )
        }) {
            return None;
        }
        &lower[m.end()..]
    } else {
        lower.as_str()
    };
    let mut words: Vec<_> = raw.split_whitespace().collect();
    if let Some(n) = number(&words) {
        return Some(n.to_string());
    }
    let suffix = words.pop()?;
    if suffix.chars().count() == 1 && suffix.starts_with(char::is_alphabetic) {
        return Some(format!("{}{}", number(&words)?, suffix.to_uppercase()));
    }
    static HOUSE: LazyLock<StaticRegex> =
        LazyLock::new(|| StaticRegex::new(r"^[1-9][0-9]{0,4}(?:[-/]?[а-яіїєґa-z]|/[0-9]{1,4})?$"));
    if words.is_empty() && HOUSE.is_match(suffix) {
        return Some(suffix.to_owned());
    }
    None
}

pub(crate) fn missing_number(text: &str) -> bool {
    matches!(
        text.trim_matches(|c: char| !c.is_alphanumeric())
            .to_lowercase()
            .as_str(),
        "будинк"
            | "будинок"
            | "будинку"
            | "номер"
            | "дом"
            | "дім"
            | "будинок номер"
            | "дом номер"
    )
}
