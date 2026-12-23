//! The framework's mock issuer (emcp-tests/tests/auth.rs) for the ledger's auth suites: OIDC discovery and a JWKS on
//! loopback, tokens signed with a throwaway P-256 key. Included by each test crate with `#[path]`.
#![allow(dead_code)]

use aws_lc_rs::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair},
};
use axum::{Json, Router, routing::get};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode, get_current_timestamp};
use serde_json::json;

/// The ledger's public MCP URL in these suites: every token's audience.
pub const RESOURCE: &str = "https://theorycraft.example";

/// The framework's mock issuer: OIDC discovery and a JWKS on loopback, tokens signed with a throwaway P-256 key.
pub struct Issuer {
    pub url: String,
    key: EncodingKey,
}

impl Issuer {
    pub async fn start() -> Self {
        Self::start_on(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(), Router::new()).await
    }

    /// The issuer on `listener`, which also serves `extra`'s routes.
    pub async fn start_on(listener: tokio::net::TcpListener, extra: Router) -> Self {
        let pair = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new()).unwrap();
        let key = EncodingKey::from_ec_der(pair.as_ref());
        let public = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pair.as_ref()).unwrap().public_key().as_ref().to_vec();
        let jwks = json!({"keys":[{"kid":"test","kty":"EC","alg":"ES256","crv":"P-256","use":"sig",
            "x": B64.encode(&public[1..33]), "y": B64.encode(&public[33..])}]});
        let url = format!("http://{}", listener.local_addr().unwrap());
        let doc = json!({"issuer": url, "jwks_uri": format!("{url}/jwks.json")});
        let routes = extra
            .route("/.well-known/openid-configuration", get(move || async move { Json(doc) }))
            .route("/jwks.json", get(move || async move { Json(jwks) }));
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        Self { url, key }
    }

    pub fn token(&self, sub: &str) -> String {
        self.token_with(sub, json!({}))
    }

    /// A token for `sub` carrying `extra` claims too (e.g. `name`, `email`).
    pub fn token_with(&self, sub: &str, extra: serde_json::Value) -> String {
        let mut claims = json!({"iss": self.url, "sub": sub, "aud": RESOURCE, "exp": get_current_timestamp() + 600});
        if let (Some(c), Some(x)) = (claims.as_object_mut(), extra.as_object()) {
            c.extend(x.clone());
        }
        let mut h = Header::new(Algorithm::ES256);
        h.kid = Some("test".into());
        encode(&h, &claims, &self.key).unwrap()
    }
}
