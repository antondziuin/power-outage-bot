# Security Policy

## Reporting a Vulnerability

If you discover a security issue in `power-outage-bot`, please do not open a public
GitHub issue with exploit details. Instead, report it privately via GitHub Security
Advisories on this repository.

Please include:
- A description of the vulnerability and affected component (`dtek-worker`, `dtek-webapp`,
  `dtek-snapshot`, or a crate under `crates/`).
- Steps to reproduce or a minimal proof of concept.
- Any suggested remediation or mitigation.

## Security Architecture Highlights

- **Fail-closed Mini App authentication**: Telegram `initData` HMAC-SHA256 validation and
  signed short-lived launch tokens (`HMAC-SHA256` with domain separation) are enforced in
  production mode; non-localhost binds fail closed if auth is misconfigured.
- **Strict HTML/CSS template validation**: Custom schedule HTML templates are parsed and
  re-serialized against an explicit tag, attribute, CSS property, and placeholder allowlist
  before rendering in `chrome-headless-shell`.
- **Outbound transport & secret redaction**: Credentials, bot tokens, and URL userinfo are
  redacted from logs and diagnostic problem sinks; HTTPS is enforced for remote endpoints.
- **Configuration hygiene**: Never commit real `worker.json`, `web.json`, `.env`, or
  SQLite database files. Use the templates in `config/` and inject secrets via systemd
  `LoadCredential=` or environment variables.
