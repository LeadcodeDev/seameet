use std::str::FromStr;
use std::time::Duration;

use uuid::Uuid;

use crate::auth_jwks::{JwksConfig, DEFAULT_PID_NAMESPACE};

const JWKS_URL: &str = "SEAMEET_JWKS_URL";
const OIDC_ISSUER: &str = "SEAMEET_OIDC_ISSUER";
const OIDC_AUDIENCE: &str = "SEAMEET_OIDC_AUDIENCE";
const AUTH_TOKEN: &str = "SEAMEET_AUTH_TOKEN";
const HOST_TOKEN: &str = "SEAMEET_HOST_TOKEN";
const ALLOW_UNAUTHENTICATED: &str = "SEAMEET_ALLOW_UNAUTHENTICATED";
pub const MIN_SECRET_LEN: usize = 32;

/// How joins are authenticated, as configured by the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthConfig {
    Jwks(JwksConfig),
    SharedSecret {
        token: String,
        host_token: Option<String>,
    },
    Open {
        host_token: Option<String>,
    },
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("incomplete JWKS configuration: {} must be set", .0.join(", "))]
    IncompleteJwks(Vec<&'static str>),
    #[error("SEAMEET_JWKS_URL must be an https:// URL")]
    InsecureJwksUrl,
    #[error(
        "no authentication configured: set SEAMEET_AUTH_TOKEN, or SEAMEET_JWKS_URL with \
         SEAMEET_OIDC_ISSUER and SEAMEET_OIDC_AUDIENCE, or SEAMEET_ALLOW_UNAUTHENTICATED=true \
         to admit anyone"
    )]
    NoAuthentication,
    #[error("SEAMEET_ALLOW_UNAUTHENTICATED is set together with {0}: remove one of them")]
    OpenWithAuthentication(&'static str),
    #[error("{name} must be `true` or `false`, got {value:?}")]
    InvalidFlag { name: &'static str, value: String },
    #[error(
        "SEAMEET_HOST_TOKEN is not used with JWKS: grant the host role with the \
         seameet_role and seameet_room claims and unset it"
    )]
    HostTokenWithJwks,
    #[error(
        "SEAMEET_HOST_TOKEN must differ from SEAMEET_AUTH_TOKEN, or every participant is host"
    )]
    HostTokenIsAuthToken,
    #[error(
        "{0} must be at least {MIN_SECRET_LEN} characters: generate it with `openssl rand -hex 32`"
    )]
    WeakSecret(&'static str),
    #[error("{name} must be a whole number of seconds, got {value:?}")]
    InvalidSeconds { name: &'static str, value: String },

    #[error("SEAMEET_SYSTEM_IDENTITY_KEY must be 64 hexadecimal characters (32 bytes)")]
    InvalidIdentityKey,
}

pub const SYSTEM_IDENTITY_KEY: &str = "SEAMEET_SYSTEM_IDENTITY_KEY";

/// Secret bytes of the key that signs the announcements of server apps such
/// as the recorder, from `SEAMEET_SYSTEM_IDENTITY_KEY`. `None` lets the
/// library generate one, whose fingerprint changes at every start.
pub fn system_identity_secret(
    env: impl Fn(&str) -> Option<String>,
) -> Result<Option<[u8; 32]>, ConfigError> {
    let Some(value) = env(SYSTEM_IDENTITY_KEY).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let digits = value.trim().as_bytes();
    let mut secret = [0u8; 32];
    if digits.len() != 2 * secret.len() {
        return Err(ConfigError::InvalidIdentityKey);
    }
    for (byte, [high, low]) in secret.iter_mut().zip(digits.as_chunks::<2>().0) {
        let high = char::from(*high).to_digit(16);
        let low = char::from(*low).to_digit(16);
        match (high, low) {
            (Some(high), Some(low)) => *byte = (high * 16 + low) as u8,
            _ => return Err(ConfigError::InvalidIdentityKey),
        }
    }
    Ok(Some(secret))
}

pub const RECORDING_SHUTDOWN_GRACE_SECS: &str = "SEAMEET_RECORDING_SHUTDOWN_GRACE_SECS";

/// How long recordings get to finalise at shutdown, from
/// `SEAMEET_RECORDING_SHUTDOWN_GRACE_SECS`. `None` keeps the library default.
pub fn recording_shutdown_grace(
    env: impl Fn(&str) -> Option<String>,
) -> Result<Option<Duration>, ConfigError> {
    let Some(value) = env(RECORDING_SHUTDOWN_GRACE_SECS).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    match value.trim().parse() {
        Ok(secs) => Ok(Some(Duration::from_secs(secs))),
        Err(_) => Err(ConfigError::InvalidSeconds {
            name: RECORDING_SHUTDOWN_GRACE_SECS,
            value,
        }),
    }
}

/// Reads the authentication settings through `env`, which returns the value
/// of a variable. A variable that is empty counts as unset.
///
/// JWKS needs `SEAMEET_JWKS_URL`, `SEAMEET_OIDC_ISSUER` and
/// `SEAMEET_OIDC_AUDIENCE` together and takes precedence over
/// `SEAMEET_AUTH_TOKEN`. Without either, the server only starts when
/// `SEAMEET_ALLOW_UNAUTHENTICATED` is true.
///
/// `SEAMEET_HOST_TOKEN` is the bearer that grants the host role in the
/// shared-secret and open modes. JWKS tokens carry the role themselves.
pub fn auth_config(env: impl Fn(&str) -> Option<String>) -> Result<AuthConfig, ConfigError> {
    let get = |name: &str| env(name).filter(|value| !value.trim().is_empty());

    let jwks = [JWKS_URL, OIDC_ISSUER, OIDC_AUDIENCE].map(|name| (name, get(name)));
    let jwks = if jwks.iter().all(|(_, value)| value.is_none()) {
        None
    } else {
        match jwks {
            [(_, Some(jwks_url)), (_, Some(issuer)), (_, Some(audience))] => Some(JwksConfig {
                issuer,
                audience,
                jwks_url: https_url(jwks_url)?,
                pid_namespace: get("SEAMEET_PID_NAMESPACE")
                    .and_then(|s| Uuid::from_str(s.trim()).ok())
                    .unwrap_or(DEFAULT_PID_NAMESPACE),
            }),
            partial => {
                return Err(ConfigError::IncompleteJwks(
                    partial
                        .into_iter()
                        .filter(|(_, value)| value.is_none())
                        .map(|(name, _)| name)
                        .collect(),
                ))
            }
        }
    };

    let token = get(AUTH_TOKEN);
    let host_token = get(HOST_TOKEN);
    for (name, secret) in [(AUTH_TOKEN, &token), (HOST_TOKEN, &host_token)] {
        if secret
            .as_ref()
            .is_some_and(|s| s.chars().count() < MIN_SECRET_LEN)
        {
            return Err(ConfigError::WeakSecret(name));
        }
    }
    let open = flag(get(ALLOW_UNAUTHENTICATED), ALLOW_UNAUTHENTICATED)?;
    match (jwks, token, open) {
        (Some(_), _, true) => Err(ConfigError::OpenWithAuthentication(JWKS_URL)),
        (None, Some(_), true) => Err(ConfigError::OpenWithAuthentication(AUTH_TOKEN)),
        (Some(_), _, false) if host_token.is_some() => Err(ConfigError::HostTokenWithJwks),
        (Some(jwks), _, false) => Ok(AuthConfig::Jwks(jwks)),
        (None, Some(token), false) if host_token.as_ref() == Some(&token) => {
            Err(ConfigError::HostTokenIsAuthToken)
        }
        (None, Some(token), false) => Ok(AuthConfig::SharedSecret { token, host_token }),
        (None, None, true) => Ok(AuthConfig::Open { host_token }),
        (None, None, false) => Err(ConfigError::NoAuthentication),
    }
}

pub const WS_ADDR: &str = "SEAMEET_WS_ADDR";
pub const BEHIND_PROXY: &str = "SEAMEET_BEHIND_PROXY";
pub const DEFAULT_WS_ADDR: &str = "0.0.0.0:3001";

pub fn ws_addr(env: impl Fn(&str) -> Option<String>) -> String {
    env(WS_ADDR)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_WS_ADDR.to_owned())
}

pub fn behind_proxy(env: impl Fn(&str) -> Option<String>) -> Result<bool, ConfigError> {
    flag(
        env(BEHIND_PROXY).filter(|v| !v.trim().is_empty()),
        BEHIND_PROXY,
    )
}

fn https_url(url: String) -> Result<String, ConfigError> {
    let url = url.trim();
    match url.get(..8) {
        Some(scheme) if scheme.eq_ignore_ascii_case("https://") && url.len() > 8 => {
            Ok(url.to_owned())
        }
        _ => Err(ConfigError::InsecureJwksUrl),
    }
}

fn flag(value: Option<String>, name: &'static str) -> Result<bool, ConfigError> {
    let Some(value) = value else {
        return Ok(false);
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(ConfigError::InvalidFlag { name, value }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const SECRET: &str = "shared-secret-of-at-least-32-chars";
    const HOST: &str = "host-secret-of-at-least-32-characters";

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| map.get(k).cloned()
    }

    const JWKS: [(&str, &str); 3] = [
        (JWKS_URL, "https://idp.example.com/jwks.json"),
        (OIDC_ISSUER, "https://idp.example.com"),
        (OIDC_AUDIENCE, "seameet"),
    ];

    #[test]
    fn partial_jwks_names_the_missing_variable() {
        for missing in [JWKS_URL, OIDC_ISSUER, OIDC_AUDIENCE] {
            let partial: Vec<_> = JWKS.into_iter().filter(|(k, _)| *k != missing).collect();
            let error = auth_config(env(&partial)).unwrap_err();
            assert_eq!(error, ConfigError::IncompleteJwks(vec![missing]));
            assert!(error.to_string().contains(missing), "{error}");
        }
    }

    #[test]
    fn partial_jwks_is_refused_even_with_another_mode_set() {
        let mut vars = vec![(JWKS_URL, "https://idp.example.com/jwks.json")];
        vars.push((AUTH_TOKEN, SECRET));
        assert_eq!(
            auth_config(env(&vars)),
            Err(ConfigError::IncompleteJwks(vec![
                OIDC_ISSUER,
                OIDC_AUDIENCE
            ]))
        );
        vars.push((ALLOW_UNAUTHENTICATED, "true"));
        assert!(matches!(
            auth_config(env(&vars)),
            Err(ConfigError::IncompleteJwks(_))
        ));
    }

    #[test]
    fn empty_jwks_variable_counts_as_missing() {
        let mut vars = JWKS.to_vec();
        vars[2] = (OIDC_AUDIENCE, " ");
        assert_eq!(
            auth_config(env(&vars)),
            Err(ConfigError::IncompleteJwks(vec![OIDC_AUDIENCE]))
        );
    }

    #[test]
    fn complete_jwks_wins_over_the_shared_secret() {
        let mut vars = JWKS.to_vec();
        vars.push((AUTH_TOKEN, SECRET));
        let Ok(AuthConfig::Jwks(config)) = auth_config(env(&vars)) else {
            panic!("expected JWKS");
        };
        assert_eq!(config.jwks_url, "https://idp.example.com/jwks.json");
        assert_eq!(config.issuer, "https://idp.example.com");
        assert_eq!(config.audience, "seameet");
        assert_eq!(config.pid_namespace, DEFAULT_PID_NAMESPACE);
    }

    #[test]
    fn jwks_url_without_https_is_refused() {
        for url in [
            "http://idp.example.com/jwks.json",
            "idp.example.com/jwks.json",
            "https://",
        ] {
            let mut vars = JWKS.to_vec();
            vars[0] = (JWKS_URL, url);
            assert_eq!(
                auth_config(env(&vars)),
                Err(ConfigError::InsecureJwksUrl),
                "{url}"
            );
        }
    }

    #[test]
    fn pid_namespace_is_read_for_jwks() {
        let mut vars = JWKS.to_vec();
        vars.push((
            "SEAMEET_PID_NAMESPACE",
            "6ba7b810-9dad-11d1-80b4-00c04fd430c8",
        ));
        let Ok(AuthConfig::Jwks(config)) = auth_config(env(&vars)) else {
            panic!("expected JWKS");
        };
        assert_eq!(config.pid_namespace, Uuid::NAMESPACE_DNS);
    }

    #[test]
    fn a_secret_shorter_than_32_characters_is_refused() {
        let short = "x".repeat(MIN_SECRET_LEN - 1);
        assert_eq!(
            auth_config(env(&[(AUTH_TOKEN, &short)])),
            Err(ConfigError::WeakSecret(AUTH_TOKEN))
        );
        assert_eq!(
            auth_config(env(&[
                (ALLOW_UNAUTHENTICATED, "true"),
                (HOST_TOKEN, &short)
            ])),
            Err(ConfigError::WeakSecret(HOST_TOKEN))
        );
        let long = "x".repeat(MIN_SECRET_LEN);
        assert!(auth_config(env(&[(AUTH_TOKEN, &long)])).is_ok());
    }

    #[test]
    fn shared_secret_is_used_when_set() {
        assert_eq!(
            auth_config(env(&[(AUTH_TOKEN, SECRET)])),
            Ok(AuthConfig::SharedSecret {
                token: SECRET.to_owned(),
                host_token: None
            })
        );
    }

    #[test]
    fn host_token_is_kept_in_shared_secret_and_open_modes() {
        assert_eq!(
            auth_config(env(&[(AUTH_TOKEN, SECRET), (HOST_TOKEN, HOST)])),
            Ok(AuthConfig::SharedSecret {
                token: SECRET.to_owned(),
                host_token: Some(HOST.to_owned())
            })
        );
        assert_eq!(
            auth_config(env(&[(ALLOW_UNAUTHENTICATED, "true"), (HOST_TOKEN, HOST)])),
            Ok(AuthConfig::Open {
                host_token: Some(HOST.to_owned())
            })
        );
        assert_eq!(
            auth_config(env(&[(ALLOW_UNAUTHENTICATED, "true"), (HOST_TOKEN, "")])),
            Ok(AuthConfig::Open { host_token: None })
        );
    }

    #[test]
    fn host_token_equal_to_the_shared_secret_is_refused() {
        assert_eq!(
            auth_config(env(&[(AUTH_TOKEN, SECRET), (HOST_TOKEN, SECRET)])),
            Err(ConfigError::HostTokenIsAuthToken)
        );
    }

    #[test]
    fn host_token_is_refused_with_jwks() {
        let mut vars = JWKS.to_vec();
        vars.push((HOST_TOKEN, HOST));
        assert_eq!(auth_config(env(&vars)), Err(ConfigError::HostTokenWithJwks));
    }

    #[test]
    fn host_token_alone_is_not_an_auth_mode() {
        assert_eq!(
            auth_config(env(&[(HOST_TOKEN, HOST)])),
            Err(ConfigError::NoAuthentication)
        );
    }

    #[test]
    fn nothing_configured_does_not_fall_back_to_open() {
        for vars in [
            vec![],
            vec![(AUTH_TOKEN, "")],
            vec![(ALLOW_UNAUTHENTICATED, "false")],
            vec![(ALLOW_UNAUTHENTICATED, "")],
        ] {
            let error = auth_config(env(&vars)).unwrap_err();
            assert_eq!(error, ConfigError::NoAuthentication);
            assert!(error.to_string().contains(ALLOW_UNAUTHENTICATED));
        }
    }

    #[test]
    fn open_mode_needs_the_explicit_flag() {
        for value in ["true", "TRUE", "1"] {
            assert_eq!(
                auth_config(env(&[(ALLOW_UNAUTHENTICATED, value)])),
                Ok(AuthConfig::Open { host_token: None })
            );
        }
        assert_eq!(
            auth_config(env(&[(ALLOW_UNAUTHENTICATED, "yes please")])),
            Err(ConfigError::InvalidFlag {
                name: ALLOW_UNAUTHENTICATED,
                value: "yes please".to_owned()
            })
        );
    }

    #[test]
    fn system_identity_secret_is_32_bytes_of_hex() {
        assert_eq!(system_identity_secret(env(&[])), Ok(None));
        let hex = "01".repeat(31) + "fF";
        let mut expected = [1u8; 32];
        expected[31] = 0xff;
        assert_eq!(
            system_identity_secret(env(&[(SYSTEM_IDENTITY_KEY, &hex)])),
            Ok(Some(expected))
        );
        for bad in ["01", &"0g".repeat(32), &"01".repeat(33)] {
            assert_eq!(
                system_identity_secret(env(&[(SYSTEM_IDENTITY_KEY, bad)])),
                Err(ConfigError::InvalidIdentityKey)
            );
        }
    }

    #[test]
    fn recording_shutdown_grace_is_a_number_of_seconds() {
        assert_eq!(recording_shutdown_grace(env(&[])), Ok(None));
        assert_eq!(
            recording_shutdown_grace(env(&[(RECORDING_SHUTDOWN_GRACE_SECS, "")])),
            Ok(None)
        );
        assert_eq!(
            recording_shutdown_grace(env(&[(RECORDING_SHUTDOWN_GRACE_SECS, "120")])),
            Ok(Some(Duration::from_secs(120)))
        );
        assert_eq!(
            recording_shutdown_grace(env(&[(RECORDING_SHUTDOWN_GRACE_SECS, "2m")])),
            Err(ConfigError::InvalidSeconds {
                name: RECORDING_SHUTDOWN_GRACE_SECS,
                value: "2m".to_owned()
            })
        );
    }

    #[test]
    fn ws_addr_defaults_and_is_overridable() {
        assert_eq!(ws_addr(env(&[])), "0.0.0.0:3001");
        assert_eq!(ws_addr(env(&[(WS_ADDR, " ")])), "0.0.0.0:3001");
        assert_eq!(
            ws_addr(env(&[(WS_ADDR, "127.0.0.1:4001")])),
            "127.0.0.1:4001"
        );
    }

    #[test]
    fn behind_proxy_is_an_explicit_flag() {
        assert_eq!(behind_proxy(env(&[])), Ok(false));
        assert_eq!(behind_proxy(env(&[(BEHIND_PROXY, "")])), Ok(false));
        assert_eq!(behind_proxy(env(&[(BEHIND_PROXY, "false")])), Ok(false));
        assert_eq!(behind_proxy(env(&[(BEHIND_PROXY, "true")])), Ok(true));
        assert_eq!(behind_proxy(env(&[(BEHIND_PROXY, "1")])), Ok(true));
        assert_eq!(
            behind_proxy(env(&[(BEHIND_PROXY, "maybe")])),
            Err(ConfigError::InvalidFlag {
                name: BEHIND_PROXY,
                value: "maybe".to_owned()
            })
        );
    }

    #[test]
    fn open_flag_conflicts_with_an_authenticated_mode() {
        assert_eq!(
            auth_config(env(&[
                (AUTH_TOKEN, SECRET),
                (ALLOW_UNAUTHENTICATED, "true")
            ])),
            Err(ConfigError::OpenWithAuthentication(AUTH_TOKEN))
        );
        let mut vars = JWKS.to_vec();
        vars.push((ALLOW_UNAUTHENTICATED, "true"));
        assert_eq!(
            auth_config(env(&vars)),
            Err(ConfigError::OpenWithAuthentication(JWKS_URL))
        );
    }
}
