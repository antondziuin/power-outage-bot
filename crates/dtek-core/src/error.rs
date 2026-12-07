use thiserror::Error;

/// Unified error type for `dtek-core` operations.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("DTEK_CONFIG_FILE must be an absolute file path.")]
    RelativeConfigFile,

    #[error("configuration file error ({path}): {message}")]
    ConfigFile { path: String, message: String },

    #[error("configuration error: {0}")]
    ConfigValidation(String),

    #[error("{0}")]
    ProviderProxy(&'static str),

    #[error("failed to configure HTTP proxy client")]
    ProxyClientBuild,

    #[error("invalid timezone identifier: {0}")]
    InvalidTimeZone(String),

    #[error("unsupported resolved audit payload format")]
    UnsupportedAuditPayloadFormat,

    #[error("invalid resolved audit payload length")]
    InvalidAuditPayloadLength,

    #[error("resolved audit payload exceeds its declared size")]
    AuditPayloadTrailingData,

    #[error("invalid UTF-8 in resolved audit payload")]
    InvalidAuditPayloadUtf8,

    #[error("audit payload compression/decompression error: {0}")]
    AuditPayloadIo(String),

    #[error("invalid launch token argument: {0}")]
    InvalidLaunchTokenArgument(&'static str),

    #[error("cryptographic error: {0}")]
    Crypto(&'static str),
}
