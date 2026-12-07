use chrono::{DateTime, Utc};
use dtek_core::auth::TelegramWebAppLaunchToken;
use url::Url;

use crate::error::InvalidArgumentError;
use crate::http_util::encode_uri_component;

/// Builds HTTPS launch URLs for the Telegram Address WebApp and Template Editor.
///
/// Faithfully ports `TelegramWebAppLaunchUrl.cs`.
pub struct TelegramWebAppLaunchUrl;

impl TelegramWebAppLaunchUrl {
    /// Resolves `post-settings.html?subscriptionId=<encoded>` relative to `setup_url`
    /// and clears any previous fragment/launch context.
    pub fn for_settings(
        setup_url: &str,
        subscription_id: &str,
    ) -> Result<String, InvalidArgumentError> {
        let mut url = sibling_page(setup_url, "post-settings.html")?;
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
            return Err(InvalidArgumentError::new(
                "A valid HTTPS Web App URL is required.",
            ));
        }
        let query = format!("subscriptionId={}", encode_uri_component(subscription_id));
        url.set_query(Some(&query));
        url.set_fragment(None);
        Ok(url.into())
    }

    /// Resolves `template-editor.html?scope={region|address}#grant=<grant>` relative to `setup_url`.
    /// The grant lives strictly in the fragment so it never hits server logs or Referer headers.
    pub fn for_template_editor(
        setup_url: &str,
        regional: bool,
        grant: &str,
    ) -> Result<String, InvalidArgumentError> {
        let trimmed_grant = grant.trim();
        if trimmed_grant.is_empty() {
            return Err(InvalidArgumentError::new(
                "Template editor grant is required.",
            ));
        }
        let mut url = sibling_page(setup_url, "template-editor.html")?;
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
            return Err(InvalidArgumentError::new(
                "A valid HTTPS Web App URL is required.",
            ));
        }
        url.set_query(Some(if regional {
            "scope=region"
        } else {
            "scope=address"
        }));
        url.set_fragment(Some(&format!("grant={}", encode_uri_component(trimmed_grant))));
        Ok(url.into())
    }

    /// Replaces or appends `name=<encoded value>` inside the URL fragment.
    pub fn with_fragment_value(
        url_str: &str,
        name: &str,
        value: &str,
    ) -> Result<String, InvalidArgumentError> {
        let mut url = parse_absolute_url(url_str)?;
        let prefix = format!("{name}=");
        let mut parts: Vec<String> = url
            .fragment()
            .unwrap_or("")
            .split('&')
            .filter(|part| !part.is_empty() && !starts_with_ignore_ascii_case(part, &prefix))
            .map(str::to_owned)
            .collect();
        parts.push(format!("{name}={}", encode_uri_component(value)));
        url.set_fragment(Some(&parts.join("&")));
        Ok(url.into())
    }

    /// Sets or removes `wizard=1` in the URL query string.
    pub fn with_wizard_hint(url_str: &str, wizard: bool) -> Result<String, InvalidArgumentError> {
        with_bool_query_flag(url_str, "wizard", wizard)
    }

    /// Sets or removes `addressOnly=1` in the URL query string.
    pub fn with_address_only_hint(
        url_str: &str,
        address_only: bool,
    ) -> Result<String, InvalidArgumentError> {
        with_bool_query_flag(url_str, "addressOnly", address_only)
    }

    /// Issues a signed `TelegramWebAppLaunchToken` and embeds it solely in the `#launch=` fragment.
    /// Rejects non-HTTPS URLs, relative URLs, and URLs containing userinfo credentials.
    pub fn build(
        url_str: &str,
        bot_token: &str,
        user_id: i64,
        subscription_id: Option<&str>,
        launch_id: Option<&str>,
    ) -> Result<String, InvalidArgumentError> {
        Self::build_at(
            url_str,
            bot_token,
            user_id,
            subscription_id,
            launch_id,
            Utc::now(),
        )
    }

    /// Deterministic timestamp variant of [`Self::build`].
    pub fn build_at(
        url_str: &str,
        bot_token: &str,
        user_id: i64,
        subscription_id: Option<&str>,
        launch_id: Option<&str>,
        now_utc: DateTime<Utc>,
    ) -> Result<String, InvalidArgumentError> {
        let mut url = Url::parse(url_str)
            .map_err(|_| InvalidArgumentError::new("A valid HTTPS Web App URL is required."))?;
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
            return Err(InvalidArgumentError::new(
                "A valid HTTPS Web App URL is required.",
            ));
        }

        let token = TelegramWebAppLaunchToken::issue(
            bot_token,
            user_id,
            subscription_id,
            now_utc,
            launch_id,
        )
        .map_err(|_| InvalidArgumentError::new("Failed to issue Web App launch token."))?;

        let mut parts: Vec<String> = url
            .fragment()
            .unwrap_or("")
            .split('&')
            .filter(|part| !part.is_empty() && !starts_with_ignore_ascii_case(part, "launch="))
            .map(str::to_owned)
            .collect();
        parts.push(format!("launch={token}"));
        url.set_fragment(Some(&parts.join("&")));
        Ok(url.into())
    }
}

fn parse_absolute_url(url_str: &str) -> Result<Url, InvalidArgumentError> {
    Url::parse(url_str).map_err(|_| InvalidArgumentError::new("A valid absolute URL is required."))
}

fn sibling_page(setup_url: &str, page: &str) -> Result<Url, InvalidArgumentError> {
    let mut url = parse_absolute_url(setup_url)?;
    let path = url.path().to_owned();
    let base_dir = match path.rfind('/') {
        Some(last_slash) => {
            let tail = path.get(last_slash + 1..).unwrap_or("");
            if tail.contains('.') {
                path.get(..=last_slash).unwrap_or("/")
            } else {
                path.as_str()
            }
        }
        None => "",
    };
    let new_path = format!("{}/{}", base_dir.trim_end_matches('/'), page);
    url.set_path(&new_path);
    Ok(url)
}

fn with_bool_query_flag(
    url_str: &str,
    flag_name: &str,
    enabled: bool,
) -> Result<String, InvalidArgumentError> {
    let mut url = parse_absolute_url(url_str)?;
    let mut parts: Vec<String> = url
        .query()
        .unwrap_or("")
        .split('&')
        .filter(|part| {
            if part.is_empty() {
                return false;
            }
            let raw_key = part.split('=').next().unwrap_or("");
            let decoded_key = percent_encoding::percent_decode_str(raw_key).decode_utf8_lossy();
            !decoded_key.eq_ignore_ascii_case(flag_name)
        })
        .map(str::to_owned)
        .collect();
    if enabled {
        parts.push(format!("{flag_name}=1"));
    }
    if parts.is_empty() {
        url.set_query(None);
    } else {
        url.set_query(Some(&parts.join("&")));
    }
    Ok(url.into())
}

fn starts_with_ignore_ascii_case(haystack: &str, prefix: &str) -> bool {
    haystack
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "123456:private-test-key";

    #[test]
    fn settings_page_resolves_from_app_directory_and_drops_old_launch() {
        let cases = [
            (
                "https://bot.example/",
                "https://bot.example/post-settings.html?subscriptionId=chat%2F1",
            ),
            (
                "https://bot.example/app",
                "https://bot.example/app/post-settings.html?subscriptionId=chat%2F1",
            ),
            (
                "https://bot.example/app/index.html?wizard=1#launch=old",
                "https://bot.example/app/post-settings.html?subscriptionId=chat%2F1",
            ),
        ];
        for (setup, expected) in cases {
            assert_eq!(
                TelegramWebAppLaunchUrl::for_settings(setup, "chat/1").unwrap(),
                expected
            );
        }
    }

    #[test]
    fn owned_settings_launch_keeps_id_in_query_and_credential_in_fragment() {
        let built = TelegramWebAppLaunchUrl::build(
            "https://bot.example.invalid/post-settings.html?subscriptionId=S123#theme=dark&launch=old",
            TOKEN,
            456,
            Some("S123"),
            None,
        )
        .unwrap();
        let url = Url::parse(&built).unwrap();
        assert_eq!(url.query(), Some("subscriptionId=S123"));
        let fragment = url.fragment().unwrap();
        assert!(fragment.starts_with("theme=dark&launch=v1."));
        assert!(!built.contains(TOKEN));
        assert!(!built.contains("launch=old"));

        let credential = fragment.split("launch=").nth(1).unwrap();
        let identity =
            TelegramWebAppLaunchToken::try_validate(Some(credential), TOKEN, Utc::now()).unwrap();
        assert_eq!(identity.user_id, 456);
        assert_eq!(
            identity.scope,
            TelegramWebAppLaunchToken::SUBSCRIPTION_SCOPE
        );
        assert_eq!(identity.subscription_id, "S123");
    }

    #[test]
    fn address_selection_launch_is_limited_to_catalog() {
        let built = TelegramWebAppLaunchUrl::build(
            "https://bot.example.invalid/",
            TOKEN,
            456,
            None,
            None,
        )
        .unwrap();
        let url = Url::parse(&built).unwrap();
        let credential = url.fragment().unwrap().strip_prefix("launch=").unwrap();
        let identity =
            TelegramWebAppLaunchToken::try_validate(Some(credential), TOKEN, Utc::now()).unwrap();
        assert_eq!(identity.scope, TelegramWebAppLaunchToken::CATALOG_SCOPE);
        assert!(identity.subscription_id.is_empty());
    }

    #[test]
    fn unsafe_launch_urls_are_rejected() {
        for bad in [
            "http://bot.example.invalid/",
            "https://private:credential@bot.example.invalid/",
            "/relative",
        ] {
            assert!(TelegramWebAppLaunchUrl::build(bad, TOKEN, 456, None, None).is_err());
            assert!(TelegramWebAppLaunchUrl::for_settings(bad, "S1").is_err());
            assert!(TelegramWebAppLaunchUrl::for_template_editor(bad, false, "grant1").is_err());
        }
        assert!(TelegramWebAppLaunchUrl::for_template_editor(
            "https://bot.example/app",
            false,
            "   "
        )
        .is_err());
        let encoded_editor = TelegramWebAppLaunchUrl::for_template_editor(
            "https://bot.example/app/index.html",
            true,
            "g1&injected=1",
        );
        assert_eq!(
            encoded_editor.ok().as_deref(),
            Some("https://bot.example/app/template-editor.html?scope=region#grant=g1%26injected%3D1")
        );
    }

    #[test]
    fn wizard_and_address_only_hints_toggle_cleanly() {
        let u =
            TelegramWebAppLaunchUrl::with_wizard_hint("https://bot.example/app?a=1", true).unwrap();
        assert_eq!(u, "https://bot.example/app?a=1&wizard=1");
        let u2 = TelegramWebAppLaunchUrl::with_wizard_hint(&u, false).unwrap();
        assert_eq!(u2, "https://bot.example/app?a=1");
        let u3 = TelegramWebAppLaunchUrl::with_address_only_hint("https://bot.example/app", true)
            .unwrap();
        assert_eq!(u3, "https://bot.example/app?addressOnly=1");
    }
}
