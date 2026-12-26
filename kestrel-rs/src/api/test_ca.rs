//! A certificate authority for tests, made fresh each time it is asked for.
//!
//! Nothing here is a fixture: the keys exist for the length of one test, so no
//! private key is ever in the repository and no certificate in it can expire.
//! `ring` makes the keys and signs; the rest is the little DER an X.509 v3
//! certificate needs, written out rather than bringing in a crate for it.

use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

const CA_NAME: &str = "Kestrel test CA";

// Object identifiers, already encoded.
const EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const ECDSA_WITH_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
const COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
const SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1d, 0x11];
const BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13];

const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const OCTET_STRING: u8 = 0x04;
const OID: u8 = 0x06;
const UTF8_STRING: u8 = 0x0c;
const GENERALIZED_TIME: u8 = 0x18;
const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;

pub struct TestCa {
    key: EcdsaKeyPair,
    certificate: Vec<u8>,
}

impl TestCa {
    pub fn new() -> Self {
        let (key, _) = new_key();
        // BasicConstraints { cA TRUE }, critical.
        let constraints = extension(BASIC_CONSTRAINTS, true, &der(SEQUENCE, &[&[0x01, 0x01, 0xff]]));
        let certificate = sign(&key, 1, CA_NAME, &key, &constraints);
        TestCa { key, certificate }
    }

    pub fn certificate(&self) -> CertificateDer<'static> {
        self.certificate.clone().into()
    }

    /// A server certificate for one DNS name, and the key to serve it with.
    pub fn issue(&self, name: &str) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
        let (key, pkcs8) = new_key();
        // GeneralNames { dNSName }, which is context tag 2.
        let names = extension(SUBJECT_ALT_NAME, false, &der(SEQUENCE, &[&der(0x82, &[name.as_bytes()])]));
        let certificate = sign(&self.key, 2, name, &key, &names);
        (certificate.into(), PrivatePkcs8KeyDer::from(pkcs8).into())
    }
}

fn new_key() -> (EcdsaKeyPair, Vec<u8>) {
    let random = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &random).unwrap();
    let key =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &random).unwrap();
    (key, pkcs8.as_ref().to_vec())
}

/// One DER element: tag, length, and the parts of its contents end to end.
fn der(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
    let body = parts.concat();
    let mut out = vec![tag];
    match body.len() {
        n @ 0..=0x7f => out.push(n as u8),
        n @ 0x80..=0xff => out.extend([0x81, n as u8]),
        n => out.extend([0x82, (n >> 8) as u8, n as u8]),
    }
    out.extend(body);
    out
}

fn common_name(name: &str) -> Vec<u8> {
    let attribute = der(SEQUENCE, &[&der(OID, &[COMMON_NAME]), &der(UTF8_STRING, &[name.as_bytes()])]);
    der(SEQUENCE, &[&der(SET, &[&attribute])])
}

fn extension(oid: &[u8], critical: bool, value: &[u8]) -> Vec<u8> {
    let critical: &[u8] = if critical { &[0x01, 0x01, 0xff] } else { &[] };
    der(SEQUENCE, &[&der(OID, &[oid]), critical, &der(OCTET_STRING, &[value])])
}

/// A certificate for `subject`'s key, issued by the test CA and signed by `issuer`.
fn sign(
    issuer: &EcdsaKeyPair,
    serial: u8,
    subject: &str,
    subject_key: &EcdsaKeyPair,
    extension: &[u8],
) -> Vec<u8> {
    let algorithm = der(SEQUENCE, &[&der(OID, &[ECDSA_WITH_SHA256])]);
    // Wide enough that no clock a test runs under is outside it.
    let validity = der(
        SEQUENCE,
        &[
            &der(GENERALIZED_TIME, &[b"20000101000000Z"]),
            &der(GENERALIZED_TIME, &[b"21000101000000Z"]),
        ],
    );
    let public_key = der(
        SEQUENCE,
        &[
            &der(SEQUENCE, &[&der(OID, &[EC_PUBLIC_KEY]), &der(OID, &[PRIME256V1])]),
            // The leading zero says no bits of the last byte are unused.
            &der(BIT_STRING, &[&[0], subject_key.public_key().as_ref()]),
        ],
    );
    let body = der(
        SEQUENCE,
        &[
            &der(0xa0, &[&der(INTEGER, &[&[2]])]), // version 3
            &der(INTEGER, &[&[serial]]),
            &algorithm,
            &common_name(CA_NAME),
            &validity,
            &common_name(subject),
            &public_key,
            &der(0xa3, &[&der(SEQUENCE, &[extension])]),
        ],
    );
    let signature = issuer.sign(&SystemRandom::new(), &body).unwrap();
    der(SEQUENCE, &[&body, &algorithm, &der(BIT_STRING, &[&[0], signature.as_ref()])])
}
