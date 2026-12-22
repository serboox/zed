use anyhow::{Context as _, Result};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use rsa::pkcs1::DecodeRsaPrivateKey as _;
use rsa::pkcs8::{DecodePrivateKey as _, EncodePublicKey as _};
use rsa::sha2::{Digest as _, Sha256};
use rsa::{Pkcs1v15Sign, PrivateKey};
use serde_json::{Value, json};

/// A private key that signs the short-lived tokens a cloud service lets its
/// holder in with.
pub(crate) struct TokenSigner {
    key: PrivateKey,
}

impl TokenSigner {
    pub(crate) fn from_pem(pem: &str, passphrase: &str) -> Result<Self> {
        let pem = format!("{}\n", pem.trim());
        let key = if pem.contains("BEGIN ENCRYPTED PRIVATE KEY") {
            if passphrase.is_empty() {
                anyhow::bail!("The private key is encrypted and needs its passphrase");
            }
            PrivateKey::from_pkcs8_encrypted_pem(&pem, passphrase).context(
                "Failed to decrypt the private key: the passphrase is wrong, or its cipher is not supported",
            )?
        } else if pem.contains("BEGIN RSA PRIVATE KEY") {
            PrivateKey::from_pkcs1_pem(&pem).context("Failed to read the RSA private key")?
        } else {
            PrivateKey::from_pkcs8_pem(&pem).context("Failed to read the private key")?
        };
        Ok(Self { key })
    }

    /// `SHA256:...` of the public half, the way Snowflake's `DESCRIBE USER` shows it.
    pub(crate) fn public_key_fingerprint(&self) -> Result<String> {
        let public_key = self
            .key
            .to_public_key()
            .to_public_key_der()
            .context("Failed to encode the public key")?;
        Ok(format!(
            "SHA256:{}",
            STANDARD.encode(Sha256::digest(public_key.as_bytes()))
        ))
    }

    /// A JSON Web Token of `claims`, signed with RS256.
    pub(crate) fn sign(&self, key_id: Option<&str>, claims: &Value) -> Result<String> {
        let mut header = json!({ "alg": "RS256", "typ": "JWT" });
        if let Some(key_id) = key_id {
            header["kid"] = key_id.into();
        }
        let signed = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let signature = self
            .key
            .sign_with_rng(
                &mut getrandom::SysRng,
                Pkcs1v15Sign::new::<Sha256>(),
                &Sha256::digest(signed.as_bytes()),
            )
            .context("Failed to sign the access token")?;
        Ok(format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature)))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const PASSPHRASE: &str = "test passphrase";
    /// Made for these tests with `openssl pkcs8 -topk8 -v2 des3`, the command that
    /// Snowflake's documentation gives.
    pub(crate) const ENCRYPTED_KEY: &str = "-----BEGIN ENCRYPTED PRIVATE KEY-----
MIIC3DBWBgkqhkiG9w0BBQ0wSTAxBgkqhkiG9w0BBQwwJAQQOw9OCstgHXMhaBQ/
4LVhbAICCAAwDAYIKoZIhvcNAgkFADAUBggqhkiG9w0DBwQIYtFaojDdWWkEggKA
X8p0BzeoDBJ9AdmZF3t269l+KitUhcDpezV2fs+6Q6XEnb9+rnOhi07/WoDZb0M4
arrFwZUD3bK/YYgx65ZDZWcHETeUEDjOuGYZC1UEHSiCl2N9WUEA/fFW1M7vX/6H
ykaCCQCl8QSpLb9KIY1yqwg7+PgqrSsPz4zjBSE6AEfDMYMEqF2XvoEPnmQ3AzQl
W+2MEfRKgcCppWpPH0R+dR4B83DBfVrqgoM5g0fTo0NmYbg87lZR27cIXxDYYzbA
HSZmJACA/icSwJesPLK8FhDJqYOBotCXm2+FKQJBLcOxx4ChXMOvUbrks71xtLab
/S8doZZmdwMtIRz1aXKRQPORVjC0AXuS1TssM2vQsT9mVqYvIRcJMncBr1iUXrbP
JfN4TXqN9q9N7WJRs+PmBcfynj1IZEJGZRSBK7uUf0Ul7L6quFBiONj6quAlj7Ou
/VOQjDVVwl+nsiWXGmPzhYZ3pmI9pq9RH8rqF4zsqNobjY6NT4RXC125Xt0gfnTB
G6AzkWF6zzLnY2cBjrlTswRbjzPt7C23IzpZnWrKa2ZHsUde3bdaFgGBbg2TdHCm
jVycexQUDdJY2/dAOeSnUYdPfoXg3jz4qWvw/vmOr0v+ApuGPnXv1ZWc7ZlxeJvC
9PgWkjtsywl6c8I+7AFEC5oPOEa/tsdBeb1+rSkRtP7TH1RdhWUAQiio/1+pU1St
oHq5STwZ6yGA6u9TWWFchCpognDZ1YiiJiptf+skI0cD/7WENyBqMRYuPwUlHwY6
Eh/wHJdsTGvMM9sAt+VPsd3iCfulmcMYBFpzgCF8Ejcp6TateY80wnpu5WuCLWeJ
x8Bnukm7TvWs2bUSCQoQ9w==
-----END ENCRYPTED PRIVATE KEY-----
";
    /// The same key as openssl writes it without a passphrase.
    pub(crate) const PLAIN_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIICdgIBADANBgkqhkiG9w0BAQEFAASCAmAwggJcAgEAAoGBAKvHpqtfldfWhF+u
zdtnoJHfR4a6P1Ox6G38duS1dFHfCdA46KdmKAGkvaqJqSS9k8FzcWJyc5RxBW1M
dPtR2BvFn7xigwwN6hMb1u/tsn0c5RO5XLx2QpjQV0sKJcYUyFVCvOzzS4FeDUm2
jMNNiC6PBzfifPSZssa/EFw0V3ZBAgMBAAECgYEAiJwbURiQGvlPhqSGs+Dikn+F
64A8knvew3FOwC4KFn4Q2NYZN9+HG19/MpuNt1lIo0UCu+8XOcr0LOrr8V4yRP4p
nZw4WvGdQZCKi4MDbkIR8mIiAH5qOoKxcMNzCqjdySOVQf9eGRNvqNDIQ4wqM17A
JtqgI/SgDh08m96kQAECQQDXSq0J/WhGmcbgzHLzSohYtLnLiOKft2ZQ5Qdp3Rqc
JFwa82lyhqcKmQ82HA56AMtYLuxBtjDl2/WolerUUY8BAkEAzELCcmcVGYWneA9n
mV49OmzziBT1iy7L0PfkshIRvbVlQNhsVK9MKj13GMzUxVCzknZ7qXcqURszW4P4
p9knQQJAGSWg1qTh1DVMFJ/s4VwYVvwtI4gGqI88hUBrQENSQ2C/3WoHLBhsVIGS
VEisrDWBivhYIkjMp1ys8hcoycoJAQJAGcgTYv0/3IjSKoVHPkR21fkKhBKhK4As
maOwagl908Qhk529jrLRmkNH1QmFkaIuCD6MPUedP79/K/3sVMNEAQJAQtFHsCK9
BcyYpmtyQcvTtZeP6zmYk6Dfa6xEHFDd75ho1dC8t6vRCOg8IyHsQQDraWlKxV2M
TOTxWAn/scEc8g==
-----END PRIVATE KEY-----
";
    const RSA_KEY: &str = "-----BEGIN RSA PRIVATE KEY-----
MIICXAIBAAKBgQCrx6arX5XX1oRfrs3bZ6CR30eGuj9Tseht/HbktXRR3wnQOOin
ZigBpL2qiakkvZPBc3FicnOUcQVtTHT7UdgbxZ+8YoMMDeoTG9bv7bJ9HOUTuVy8
dkKY0FdLCiXGFMhVQrzs80uBXg1JtozDTYgujwc34nz0mbLGvxBcNFd2QQIDAQAB
AoGBAIicG1EYkBr5T4akhrPg4pJ/heuAPJJ73sNxTsAuChZ+ENjWGTffhxtffzKb
jbdZSKNFArvvFznK9Czq6/FeMkT+KZ2cOFrxnUGQiouDA25CEfJiIgB+ajqCsXDD
cwqo3ckjlUH/XhkTb6jQyEOMKjNewCbaoCP0oA4dPJvepEABAkEA10qtCf1oRpnG
4Mxy80qIWLS5y4jin7dmUOUHad0anCRcGvNpcoanCpkPNhwOegDLWC7sQbYw5dv1
qJXq1FGPAQJBAMxCwnJnFRmFp3gPZ5lePTps84gU9Ysuy9D35LISEb21ZUDYbFSv
TCo9dxjM1MVQs5J2e6l3KlEbM1uD+KfZJ0ECQBkloNak4dQ1TBSf7OFcGFb8LSOI
BqiPPIVAa0BDUkNgv91qBywYbFSBklRIrKw1gYr4WCJIzKdcrPIXKMnKCQECQBnI
E2L9P9yI0iqFRz5EdtX5CoQSoSuALJmjsGoJfdPEIZOdvY6y0ZpDR9UJhZGiLgg+
jD1HnT+/fyv97FTDRAECQELRR7AivQXMmKZrckHL07WXj+s5mJOg32usRBxQ3e+Y
aNXQvLer0QjoPCMh7EEA62lpSsVdjEzk8VgJ/7HBHPI=
-----END RSA PRIVATE KEY-----
";
    /// From `openssl dgst -sha256` over the public key.
    pub(crate) const FINGERPRINT: &str = "SHA256:if87MZZXlJwh1RthVam6PjUgP8yEkdwvZdbJhHjuBxY=";

    /// The claims of a token whose signature is good.
    pub(crate) fn verified_claims(token: &str) -> Value {
        let signer = TokenSigner::from_pem(PLAIN_KEY, "").expect("the key is read");
        let (signed, signature) = token.rsplit_once('.').expect("a signature");
        signer
            .key
            .to_public_key()
            .verify(
                Pkcs1v15Sign::new::<Sha256>(),
                &Sha256::digest(signed.as_bytes()),
                &URL_SAFE_NO_PAD.decode(signature).expect("base64"),
            )
            .expect("the signature is good");
        let (_, claims) = signed.split_once('.').expect("claims");
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).expect("base64")).expect("JSON")
    }

    #[test]
    fn a_key_is_read_in_every_form_openssl_writes() {
        for (pem, passphrase) in [
            (PLAIN_KEY, ""),
            (RSA_KEY, ""),
            (ENCRYPTED_KEY, PASSPHRASE),
            // Pasted into a form, a key loses the line break at its end.
            (PLAIN_KEY.trim_end(), ""),
        ] {
            let signer = TokenSigner::from_pem(pem, passphrase).expect("the key is read");
            assert_eq!(
                signer.public_key_fingerprint().expect("a fingerprint"),
                FINGERPRINT
            );
        }
    }

    #[test]
    fn a_wrong_passphrase_is_told_from_a_missing_one() {
        let problem = |passphrase: &str| {
            let Err(error) = TokenSigner::from_pem(ENCRYPTED_KEY, passphrase) else {
                panic!("the key was read with `{passphrase}`");
            };
            error.to_string()
        };
        assert!(problem("").contains("needs its passphrase"));
        assert!(problem("wrong").contains("the passphrase is wrong"));
        assert!(TokenSigner::from_pem("not a key", "").is_err());
    }

    #[test]
    fn a_token_carries_its_claims_and_a_good_signature() {
        let signer = TokenSigner::from_pem(PLAIN_KEY, "").expect("the key is read");
        let token = signer
            .sign(Some("key-1"), &json!({ "iss": "me", "exp": 5 }))
            .expect("a token");
        assert_eq!(verified_claims(&token), json!({ "iss": "me", "exp": 5 }));
        let header = token.split('.').next().expect("a header");
        let header: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).expect("base64")).expect("JSON");
        assert_eq!(
            header,
            json!({ "alg": "RS256", "typ": "JWT", "kid": "key-1" })
        );
    }
}
