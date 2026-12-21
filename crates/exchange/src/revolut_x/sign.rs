//! Revolut X request signing: Ed25519 over `timestamp + METHOD + path +
//! query + body` (no separators, path from `/api`, query without `?`,
//! body as sent), base64 in `X-Revx-Signature`.

use crate::ExchangeError;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ring::signature::Ed25519KeyPair;

/// An API key and the Ed25519 private key that signs its requests. Read
/// from the environment only (invariant 6); `Debug` shows neither.
pub struct RevxKeys {
    api_key: String,
    signer: Ed25519KeyPair,
}

impl std::fmt::Debug for RevxKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RevxKeys(..)")
    }
}

impl RevxKeys {
    /// `api_key` as Revolut X issued it; `private_key` = the PEM text of an
    /// Ed25519 PKCS#8 key (`openssl genpkey -algorithm ed25519`), or its
    /// base64 body alone. Errors never quote either value.
    pub fn new(api_key: &str, private_key: &str) -> Result<Self, ExchangeError> {
        let api_key = api_key.trim();
        // It goes into a header: anything else would be refused there or
        // split the request.
        if api_key.is_empty() || !api_key.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(ExchangeError::Credentials(
                "the Revolut X API key must be letters and digits".into(),
            ));
        }
        let body: String = private_key
            .replace("\\n", "\n")
            .lines()
            .filter(|l| !l.trim_start().starts_with("-----"))
            .flat_map(|l| l.chars().filter(|c| !c.is_whitespace()))
            .collect();
        let der = STANDARD.decode(body).map_err(|_| {
            ExchangeError::Credentials("the Revolut X private key is not PEM or base64".into())
        })?;
        let signer = Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der).map_err(|_| {
            ExchangeError::Credentials(
                "the Revolut X private key is not an Ed25519 PKCS#8 key".into(),
            )
        })?;
        Ok(Self {
            api_key: api_key.to_owned(),
            signer,
        })
    }

    /// Keys from the variables `api_var` and `private_var` (defaults
    /// [`super::API_KEY_VAR`], [`super::PRIVATE_KEY_VAR`]). A missing one
    /// is named, its value never shown.
    pub fn from_env_named(api_var: &str, private_var: &str) -> Result<Self, ExchangeError> {
        let need = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| ExchangeError::Credentials(format!("{name} is not set")))
        };
        Self::new(&need(api_var)?, &need(private_var)?)
            .map_err(|e| ExchangeError::Credentials(format!("{api_var} / {private_var}: {e}")))
    }

    /// [`from_env_named`](Self::from_env_named) with the default names.
    pub fn from_env() -> Result<Self, ExchangeError> {
        Self::from_env_named(super::API_KEY_VAR, super::PRIVATE_KEY_VAR)
    }

    /// The `X-Revx-API-Key` header.
    pub(crate) fn api_key(&self) -> &str {
        &self.api_key
    }

    /// The `X-Revx-Signature` of a request: base64 Ed25519 signature of
    /// [`message`].
    pub(crate) fn sign(&self, message: &str) -> String {
        STANDARD.encode(self.signer.sign(message.as_bytes()).as_ref())
    }
}

/// What Revolut X signs: `timestamp` (ms, as in `X-Revx-Timestamp`), the
/// method upper-case, `path` from `/api`, `query` without `?`, `body`
/// exactly as sent (empty for GET).
pub(crate) fn message(timestamp: i64, method: &str, path: &str, query: &str, body: &str) -> String {
    format!(
        "{timestamp}{}{path}{query}{body}",
        method.to_ascii_uppercase()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway key made for this test (`openssl genpkey -algorithm
    /// ed25519`, OpenSSL 4.1.0); the expected signatures are
    /// `openssl pkeyutl -sign -rawin` over the same bytes, so they don't
    /// come from the code under test.
    const PEM: &str = "-----BEGIN PRIVATE KEY-----\n\
        MC4CAQAwBQYDK2VwBCIEIEMpZhn88pw2t+HFfT8HJlJXoAZ1Zwbp8UqHp3agtdJJ\n\
        -----END PRIVATE KEY-----\n";
    const KEY: &str = "AbCdEf0123456789AbCdEf0123456789AbCdEf0123456789AbCdEf0123456789";

    /// The reference's example message (its body with `side` lower-case,
    /// as the order schema has it).
    #[test]
    fn signs_as_openssl_does() {
        let k = RevxKeys::new(KEY, PEM).unwrap();
        let body = r#"{"client_order_id":"3b364427-1f4f-4f66-9935-86b6fb115d26","symbol":"BTC-USD","side":"buy","order_configuration":{"limit":{"base_size":"0.1","price":"90000.1"}}}"#;
        let m = message(1765360896219, "post", "/api/1.0/orders", "", body);
        assert_eq!(m, format!("1765360896219POST/api/1.0/orders{body}"));
        assert_eq!(
            k.sign(&m),
            "ORwlw+IkQ3yAwIXw4mlbHvksIxbqi7YSjCk441jxhd/tqNYVMs4N0TE0l0xED/QvGg5uyLS9cdPTvaWNh6OeBg=="
        );
        let m = message(
            1765360896219,
            "GET",
            "/api/1.0/candles/BTC-USD",
            "interval=60&since=1&until=2",
            "",
        );
        assert_eq!(
            k.sign(&m),
            "bU7vRIKoPFrQN3pRO7Lk+eyj9gC2B33AtGGb59dufH2nbZCzJtI799wEjRO78Np6f5J2QVI8LvQOLLmaJK3kCw=="
        );
    }

    /// The PEM text, its body on one line, or with `\n` written out (an
    /// env file's escape) all load the same key; garbage and a key with
    /// header-breaking characters are refused without quoting them.
    #[test]
    fn reads_the_key_as_env_files_hold_it() {
        let body = "MC4CAQAwBQYDK2VwBCIEIEMpZhn88pw2t+HFfT8HJlJXoAZ1Zwbp8UqHp3agtdJJ";
        let escaped = PEM.replace('\n', "\\n");
        let m = message(1, "GET", "/api/1.0/x", "", "");
        let want = RevxKeys::new(KEY, PEM).unwrap().sign(&m);
        for text in [body, escaped.as_str()] {
            assert_eq!(RevxKeys::new(KEY, text).unwrap().sign(&m), want);
        }
        let err = RevxKeys::new(KEY, "not a key!").unwrap_err().to_string();
        assert!(!err.contains("not a key"), "{err}");
        assert!(RevxKeys::new(KEY, "AAAA").is_err());
        assert!(RevxKeys::new("abc\r\nX-Evil: 1", PEM).is_err());
        assert!(RevxKeys::new("", PEM).is_err());
        assert_eq!(
            format!("{:?}", RevxKeys::new(KEY, PEM).unwrap()),
            "RevxKeys(..)"
        );
    }
}
