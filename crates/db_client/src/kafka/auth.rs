use std::num::NonZeroU32;

use anyhow::{Context as _, Result};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::rand::{SecureRandom as _, SystemRandom};
use ring::{digest, hmac, pbkdf2};

use crate::connection::SaslMechanism;

/// A server that asks for more than this is not protecting a password but
/// keeping the client busy. Kafka's own default is 4096.
const MOST_ITERATIONS: u32 = 10_000_000;

#[derive(Clone)]
pub(crate) struct Credentials {
    pub(crate) mechanism: SaslMechanism,
    pub(crate) username: String,
    pub(crate) password: String,
}

impl Credentials {
    /// `PLAIN` is the name and the password as they are.
    pub(crate) fn plain_message(&self) -> Vec<u8> {
        format!("\0{}\0{}", self.username, self.password).into_bytes()
    }
}

struct Algorithms {
    pbkdf2: pbkdf2::Algorithm,
    hmac: hmac::Algorithm,
    digest: &'static digest::Algorithm,
}

/// The client's side of SCRAM (RFC 5802): both sides prove that they know the
/// password without sending it.
pub(crate) struct Scram<'a> {
    credentials: &'a Credentials,
    algorithms: Algorithms,
    nonce: String,
    first_message_bare: String,
}

/// The last word of the client, and what the server has to answer to it.
pub(crate) struct ScramProof {
    pub(crate) message: String,
    server_signature: Vec<u8>,
}

impl<'a> Scram<'a> {
    pub(crate) fn new(credentials: &'a Credentials) -> Result<Self> {
        let mut random = [0; 24];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| anyhow::anyhow!("The system gave no random numbers"))?;
        Self::with_nonce(credentials, STANDARD.encode(random))
    }

    fn with_nonce(credentials: &'a Credentials, nonce: String) -> Result<Self> {
        let algorithms = match credentials.mechanism {
            SaslMechanism::ScramSha256 => Algorithms {
                pbkdf2: pbkdf2::PBKDF2_HMAC_SHA256,
                hmac: hmac::HMAC_SHA256,
                digest: &digest::SHA256,
            },
            SaslMechanism::ScramSha512 => Algorithms {
                pbkdf2: pbkdf2::PBKDF2_HMAC_SHA512,
                hmac: hmac::HMAC_SHA512,
                digest: &digest::SHA512,
            },
            SaslMechanism::None | SaslMechanism::Plain => {
                anyhow::bail!("this way of logging in is not SCRAM")
            }
        };
        let username = credentials.username.replace('=', "=3D").replace(',', "=2C");
        Ok(Self {
            credentials,
            algorithms,
            first_message_bare: format!("n={username},r={nonce}"),
            nonce,
        })
    }

    pub(crate) fn first_message(&self) -> String {
        format!("n,,{}", self.first_message_bare)
    }

    pub(crate) fn prove(&self, server_first: &[u8]) -> Result<ScramProof> {
        let server_first =
            std::str::from_utf8(server_first).context("The broker's challenge is not text")?;
        let nonce = attribute(server_first, "r")?;
        if !nonce.starts_with(&self.nonce) || nonce.len() == self.nonce.len() {
            anyhow::bail!("The broker's challenge is not an answer to this client");
        }
        let salt = STANDARD
            .decode(attribute(server_first, "s")?)
            .context("The broker's challenge has a broken salt")?;
        let iterations = attribute(server_first, "i")?
            .parse::<u32>()
            .ok()
            .filter(|iterations| *iterations <= MOST_ITERATIONS)
            .and_then(NonZeroU32::new)
            .context("The broker's challenge has an impossible number of iterations")?;

        let mut salted_password = vec![0; self.algorithms.digest.output_len()];
        pbkdf2::derive(
            self.algorithms.pbkdf2,
            iterations,
            &salt,
            self.credentials.password.as_bytes(),
            &mut salted_password,
        );
        let sign =
            |key: &[u8], text: &[u8]| hmac::sign(&hmac::Key::new(self.algorithms.hmac, key), text);
        let client_key = sign(&salted_password, b"Client Key");
        let stored_key = digest::digest(self.algorithms.digest, client_key.as_ref());
        // `biws` is `n,,` in base64: no binding to the TLS connection.
        let without_proof = format!("c=biws,r={nonce}");
        let signed = format!("{},{server_first},{without_proof}", self.first_message_bare);
        let client_signature = sign(stored_key.as_ref(), signed.as_bytes());
        let proof: Vec<u8> = client_key
            .as_ref()
            .iter()
            .zip(client_signature.as_ref())
            .map(|(left, right)| left ^ right)
            .collect();
        let server_key = sign(&salted_password, b"Server Key");
        let server_signature = sign(server_key.as_ref(), signed.as_bytes());
        Ok(ScramProof {
            message: format!("{without_proof},p={}", STANDARD.encode(proof)),
            server_signature: server_signature.as_ref().to_vec(),
        })
    }
}

impl ScramProof {
    pub(crate) fn check(&self, server_final: &[u8]) -> Result<()> {
        let server_final =
            std::str::from_utf8(server_final).context("The broker's answer is not text")?;
        if let Ok(problem) = attribute(server_final, "e") {
            anyhow::bail!("The broker refused the user name or the password: {problem}");
        }
        let signature = STANDARD
            .decode(attribute(server_final, "v")?)
            .context("The broker's answer has a broken signature")?;
        if signature != self.server_signature {
            anyhow::bail!("The broker does not know the password, so it is not the right one");
        }
        Ok(())
    }
}

fn attribute<'a>(message: &'a str, name: &str) -> Result<&'a str> {
    message
        .split(',')
        .find_map(|attribute| attribute.strip_prefix(name)?.strip_prefix('='))
        .with_context(|| format!("The broker's answer has no `{name}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credentials(mechanism: SaslMechanism, username: &str) -> Credentials {
        Credentials {
            mechanism,
            username: username.to_string(),
            password: "pencil".to_string(),
        }
    }

    /// The exchange printed in RFC 7677.
    #[test]
    fn scram_goes_as_in_the_standard() {
        let credentials = credentials(SaslMechanism::ScramSha256, "user");
        let scram = Scram::with_nonce(&credentials, "rOprNGfwEbeRWgbNEkqO".to_string())
            .expect("it is SCRAM");
        assert_eq!(scram.first_message(), "n,,n=user,r=rOprNGfwEbeRWgbNEkqO");
        let proof = scram
            .prove(
                b"r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096",
            )
            .expect("the challenge is answered");
        assert_eq!(
            proof.message,
            "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="
        );
        proof
            .check(b"v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=")
            .expect("the server knows the password");
        assert!(proof.check(b"v=AAAA").is_err());
        let refusal = proof.check(b"e=invalid-proof").expect_err("it is refused");
        assert!(refusal.to_string().contains("invalid-proof"));
    }

    #[test]
    fn a_challenge_that_is_not_ours_is_refused() {
        let credentials = credentials(SaslMechanism::ScramSha512, "user");
        let scram = Scram::with_nonce(&credentials, "mine".to_string()).expect("it is SCRAM");
        for challenge in [
            "r=other,s=QUJD,i=4096",
            "r=mine,s=QUJD,i=4096",
            "r=mine2,s=!,i=4096",
            "r=mine2,s=QUJD,i=0",
            "r=mine2,s=QUJD,i=4294967295",
            "r=mine2,s=QUJD",
            "",
        ] {
            assert!(scram.prove(challenge.as_bytes()).is_err(), "{challenge}");
        }
        assert!(scram.prove(b"r=mine2,s=QUJD,i=1").is_ok());
        assert!(scram.prove(b"\xff").is_err());
    }

    #[test]
    fn a_name_cannot_add_fields_of_its_own() {
        let credentials = credentials(SaslMechanism::ScramSha256, "a,r=b");
        let scram = Scram::with_nonce(&credentials, "x".to_string()).expect("it is SCRAM");
        assert_eq!(scram.first_message(), "n,,n=a=2Cr=3Db,r=x");
    }

    #[test]
    fn plain_sends_both_after_an_empty_identity() {
        let credentials = credentials(SaslMechanism::Plain, "user");
        assert_eq!(credentials.plain_message(), b"\0user\0pencil");
        assert!(Scram::new(&credentials).is_err());
    }
}
