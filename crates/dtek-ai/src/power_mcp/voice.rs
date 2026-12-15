//! Private Telegram voice messages. The optional Ukrainian recognizer and
//! the free OpenRouter fallback have independent credentials and quotas.
use super::{json, openrouter, read_bounded_bytes, Duration, Value};
use crate::regex_util::StaticRegex;
use reqwest::{Client, RequestBuilder};
use std::{sync::LazyLock, time::Instant};
use tokio::{sync::Semaphore, time::timeout};

const API: &str = "https://api.assemblyai.com/v2";
static SLOTS: Semaphore = Semaphore::const_new(2);
static RETRY_AFTER: super::SyncMutex<Option<Instant>> = super::SyncMutex::new(None);

fn assembly_key() -> Option<String> {
    if std::env::var("DTEK_ASSEMBLYAI_VOICE_ENABLED").as_deref() != Ok("1") {
        return None;
    }
    let key = std::env::var("DTEK_ASSEMBLYAI_API_KEY").ok()?;
    (!key.trim().is_empty()).then(|| key.trim().to_owned())
}

pub fn voice_enabled() -> bool {
    assembly_key().is_some() || openrouter::voice_enabled()
}

pub async fn transcribe_voice(audio: &[u8]) -> Option<String> {
    if audio.len() > 2 * 1024 * 1024 || !audio.starts_with(b"OggS") {
        return None;
    }
    let client = crate::http_util::build_direct_http_client().ok()?;
    let key = assembly_key().filter(|_| !RETRY_AFTER.lock().is_some_and(|t| t > Instant::now()));
    recognize(
        &client,
        API,
        key.as_deref(),
        audio,
        openrouter::transcribe_voice(audio),
    )
    .await
}

async fn recognize(
    client: &Client,
    api: &str,
    key: Option<&str>,
    audio: &[u8],
    fallback: impl std::future::Future<Output = Option<String>>,
) -> Option<String> {
    if let (Some(key), Ok(_slot)) = (key, SLOTS.try_acquire()) {
        let primary = assembly(client, api, key, audio);
        if let Ok(Some((text, confidence))) = timeout(Duration::from_secs(11), primary).await {
            if crate::spoken::missing_number(&text) && confidence.is_some_and(|score| score < 0.6) {
                let second = timeout(Duration::from_secs(4), fallback)
                    .await
                    .ok()
                    .flatten();
                if let Some(number) = second.as_deref().and_then(crate::spoken::house) {
                    return Some(format!("будинок {number}"));
                }
            }
            return Some(normalize(&text));
        }
    }
    fallback.await.map(|text| normalize(&text))
}

async fn request(req: RequestBuilder, auth: &reqwest::header::HeaderValue) -> Option<Value> {
    let res = req
        .header(reqwest::header::AUTHORIZATION, auth.clone())
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        // Do not keep uploading recordings when credentials or credit are exhausted.
        if res.url().host_str() == Some("api.assemblyai.com") {
            let delay = match res.status().as_u16() {
                401..=403 => 3600,
                429 => 60,
                _ => 15,
            };
            *RETRY_AFTER.lock() = Some(Instant::now() + Duration::from_secs(delay));
        }
        return None;
    }
    let bytes = read_bounded_bytes(res, 256 * 1024).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn authorization(key: &str) -> Option<reqwest::header::HeaderValue> {
    let mut auth = reqwest::header::HeaderValue::from_str(key).ok()?;
    auth.set_sensitive(true);
    Some(auth)
}

// Clean up this request's transcript on success, failure or navigation away.
// The only URL used with the credential is built from our own API base and a checked ID.
struct Transcript(RequestBuilder);
impl Drop for Transcript {
    fn drop(&mut self) {
        if let Some(delete) = self.0.try_clone() {
            tokio::spawn(async move {
                let _ = delete.timeout(Duration::from_secs(4)).send().await;
            });
        }
    }
}

async fn assembly(
    client: &Client,
    api: &str,
    key: &str,
    audio: &[u8],
) -> Option<(String, Option<f64>)> {
    let auth = authorization(key)?;
    let upload = request(
        client
            .post(format!("{api}/upload"))
            .header("Content-Type", "application/octet-stream")
            .body(audio.to_vec()),
        &auth,
    )
    .await?;
    let url = crate::http_util::validate_https_endpoint(upload["upload_url"].as_str()?)?;
    let mut job = request(
        client.post(format!("{api}/transcript")).json(
            &json!({"audio_url":url.as_str(),"speech_models":["universal-2"],"language_code":"uk"}),
        ),
        &auth,
    )
    .await?;
    let id = job["id"].as_str()?;
    if id.is_empty()
        || id.len() > 100
        || !id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return None;
    }
    let endpoint = format!("{api}/transcript/{id}");
    let _cleanup = Transcript(
        client
            .delete(&endpoint)
            .header(reqwest::header::AUTHORIZATION, auth.clone()),
    );
    loop {
        match job["status"].as_str()? {
            "completed" => {
                let text = job["text"].as_str()?.trim();
                return (!text.is_empty()
                    && text.chars().count() <= 640
                    && text.chars().any(char::is_alphanumeric)
                    && !text.chars().any(|c| c.is_control() && !c.is_whitespace()))
                .then(|| {
                    (
                        text.split_whitespace().collect::<Vec<_>>().join(" "),
                        job["confidence"].as_f64(),
                    )
                });
            }
            "queued" | "processing" => {
                tokio::time::sleep(Duration::from_millis(750)).await;
                job = request(client.get(&endpoint), &auth).await?;
            }
            _ => return None,
        }
    }
}

// Repair common speech errors only in the context of a power question.
// A split adjective is joined for fuzzy catalogue lookup, never rewritten
// to an assumed street, town or house number.
pub(super) fn normalize(text: &str) -> String {
    static WHEN: LazyLock<StaticRegex> = LazyLock::new(|| {
        StaticRegex::new(
            r"(?i)\bчерез\s+(?:хіки|хекі|сколько|скільки)\s+в[иы]мкну(?:ть)?\s+(?:сл[іи]тло|св[іе]тл(?:о|ую)|свет)\b",
        )
    });
    static LIGHT: LazyLock<StaticRegex> = LazyLock::new(|| {
        StaticRegex::new(
            r"(?i)\b(увімкнуть|вимкнуть|включать|відключать|дадуть)\s+(?:сл[іи]тло|светлую|светло)\b",
        )
    });
    static SPLIT: LazyLock<StaticRegex> = LazyLock::new(|| {
        StaticRegex::new(
            r"(?i)\b(на|по)\s+([а-яіїєґы]{3,}(?:ень|не|ні))\s+к(?:иїв|иев)с[ь]?к(?:ій|ий|ой|а|ая)([ ,]+\d)",
        )
    });
    // ASR can devoice the initial consonant, or split "по Києву".
    // Restrict both repairs to explicit numbered group requests.
    static GROUP: LazyLock<StaticRegex> = LazyLock::new(|| {
        StaticRegex::new(r"(?i)\b[хгґ]рупп?(у|а|і|и|ою)\s+([1-9]\d{0,2})(?:[.,](\d{1,2}))?\b")
    });
    static KYIV: LazyLock<StaticRegex> = LazyLock::new(|| {
        StaticRegex::new(
            r"(?i)\b(груп(?:а|у|і|и|ою)|черг[аиу]|черзі)\s+([1-9]\d{0,2}(?:\.\d{1,2})?)[, ]+\s*(?:поки його|покиєву|по києву|по кіо)(\s+мені)?[.?!]*$",
        )
    });
    let text = GROUP.replace_all(text, |m: &regex::Captures<'_>| {
        let word = if m[0].starts_with(char::is_uppercase) {
            "Груп"
        } else {
            "груп"
        };
        let mut group = format!("{word}{} {}", &m[1], &m[2]);
        if let Some(suffix) = m.get(3) {
            group.push('.');
            group.push_str(suffix.as_str());
        }
        group
    });
    let text = KYIV.replace_all(&text, "$1 $2 у Києві$3");
    let text = WHEN.replace_all(&text, "через скільки вимкнуть світло");
    let text = LIGHT.replace_all(&text, "$1 світло");
    SPLIT
        .replace_all(&text, |m: &regex::Captures<'_>| {
            let stem = m[2].replace('ы', "и").replace('Ы', "И");
            format!("{} {stem}київській{}", &m[1], &m[3])
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    // These integration tests share the process-wide two-request limit.
    static VOICE_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    use wiremock::{
        matchers::{body_bytes, body_json, header, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[test]
    fn voice_normalization_preserves_numbers_and_meaning() {
        for input in [
            "А, через сколько вымкнуть светлую на вышне Киевский 13Б?",
            "Через хіки вимкнуть слітло на вишень київській 13-Б.",
        ] {
            let q = normalize(input);
            assert!(q.contains("через скільки вимкнуть світло на"), "{q}");
            let address = super::super::address_lookup::freeform_query(&q).unwrap();
            assert!(
                matches!(
                    address.as_str(),
                    "вишнекиївська 13Б" | "вишенькиївська 13-Б"
                ),
                "{address}"
            );
        }
        for q in [
            "Не вимкнуть світло на Київській 17/Б?",
            "Київ, Миру 2",
            "Через 10 хвилин увімкнуть світло?",
            "Коли увімкнуть світло на Вишняківській 13-Б?",
        ] {
            assert_eq!(normalize(q), q);
        }
    }

    #[tokio::test]
    async fn ukrainian_audio_uses_explicit_language_and_deletes_the_transcript() {
        let _guard = VOICE_TEST.lock().await;
        let s = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/upload"))
            .and(header("authorization", "test"))
            .and(body_bytes(b"OggS"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"upload_url":"https://cdn.example.com/upload/test"})),
            )
            .expect(1)
            .mount(&s)
            .await;
        Mock::given(method("POST")).and(path("/transcript")).and(body_json(json!({"audio_url":"https://cdn.example.com/upload/test","language_code":"uk","speech_models":["universal-2"]})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id":"audio-1","status":"queued"}))).expect(1).mount(&s).await;
        Mock::given(method("GET"))
            .and(path("/transcript/audio-1"))
            .and(header("authorization", "test"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"status":"completed","text":"Миру  27-А"})),
            )
            .expect(1)
            .mount(&s)
            .await;
        let deleted = Mock::given(method("DELETE"))
            .and(path("/transcript/audio-1"))
            .and(header("authorization", "test"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount_as_scoped(&s)
            .await;
        let c = crate::http_util::build_direct_http_client().unwrap();
        let t = recognize(&c, &s.uri(), Some("test"), b"OggS", async {
            panic!("fallback was not needed")
        })
        .await;
        assert_eq!(t.as_deref(), Some("Миру 27-А"));
        timeout(Duration::from_secs(2), deleted.wait_until_satisfied())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn low_confidence_fragment_can_recover_a_house_number_only() {
        let _guard = VOICE_TEST.lock().await;
        let s = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/upload"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"upload_url":"https://cdn.example.com/upload/test"})),
            )
            .mount(&s)
            .await;
        Mock::given(method("POST"))
            .and(path("/transcript"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"id":"audio-2","status":"completed","text":"Будинк.","confidence":0.43}),
            ))
            .mount(&s)
            .await;
        let c = crate::http_util::build_direct_http_client().unwrap();
        for (second, expected) in [
            ("1", "будинок 1"),
            ("Миру 5", "Будинк."),
            ("додай групу 1", "Будинк."),
        ] {
            let text = recognize(&c, &s.uri(), Some("test"), b"OggS", async {
                Some(second.to_owned())
            })
            .await;
            assert_eq!(text.as_deref(), Some(expected));
        }
    }

    #[tokio::test]
    async fn no_key_or_no_credit_uses_only_the_configured_fallback() {
        let _guard = VOICE_TEST.lock().await;
        let s = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/upload"))
            .respond_with(ResponseTemplate::new(402))
            .expect(1)
            .mount(&s)
            .await;
        let c = crate::http_util::build_direct_http_client().unwrap();
        for key in [None, Some("test")] {
            let t = recognize(&c, &s.uri(), key, b"OggS", async {
                Some("Група 3.2".into())
            })
            .await;
            assert_eq!(t.as_deref(), Some("Група 3.2"));
        }
    }
}
