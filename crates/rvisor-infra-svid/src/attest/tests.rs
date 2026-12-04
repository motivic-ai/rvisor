use super::aws::MAX_AWS_IID_SIG_LEN;
use super::*;

use std::collections::HashSet;

use ring::digest::{SHA256, digest};
use ring::rand::SystemRandom;
use ring::rsa::KeyPair as RsaKeyPair;
use ring::signature::RSA_PKCS1_SHA256;

use crate::ca::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, TwoLoopAuthority,
};

/// Throwaway test-only RSA-2048 PKCS#8 DER private key (never used outside unit tests).
const TEST_RSA2048_PKCS8_DER: &[u8] = &[
    0x30, 0x82, 0x04, 0xbf, 0x02, 0x01, 0x00, 0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7,
    0x0d, 0x01, 0x01, 0x01, 0x05, 0x00, 0x04, 0x82, 0x04, 0xa9, 0x30, 0x82, 0x04, 0xa5, 0x02, 0x01,
    0x00, 0x02, 0x82, 0x01, 0x01, 0x00, 0xe5, 0x1c, 0xbf, 0x11, 0x7d, 0x24, 0xdd, 0x73, 0x45, 0x4f,
    0x15, 0xa8, 0x48, 0xde, 0x4a, 0x25, 0xba, 0x7b, 0xdf, 0x73, 0x5b, 0x1a, 0x14, 0xb6, 0xaa, 0x24,
    0x40, 0x02, 0xb3, 0xe9, 0xb4, 0xac, 0x15, 0x8d, 0x82, 0xd0, 0x1c, 0xfa, 0xab, 0xa4, 0x55, 0x6c,
    0x3d, 0x84, 0xf0, 0x36, 0xdc, 0xab, 0x87, 0x4b, 0x56, 0x4c, 0xc6, 0xd6, 0xce, 0x3e, 0xb5, 0x0f,
    0x7f, 0xee, 0x21, 0x45, 0xb7, 0xd4, 0xcd, 0x73, 0xfe, 0x56, 0xe1, 0xe7, 0x8d, 0x0d, 0x46, 0x6f,
    0xec, 0x9c, 0xb3, 0x3e, 0xfe, 0x21, 0xca, 0x55, 0x08, 0xdc, 0xf3, 0x9e, 0x28, 0x26, 0xc8, 0x40,
    0xf1, 0x0a, 0xda, 0x48, 0xd7, 0xa6, 0x91, 0x86, 0x5c, 0x06, 0x4d, 0x29, 0xa6, 0x90, 0xb4, 0x6d,
    0x45, 0x4f, 0x64, 0x89, 0xc8, 0xc4, 0x45, 0x82, 0x39, 0x7a, 0xa1, 0x40, 0xe7, 0xa8, 0x3b, 0x10,
    0xde, 0x9f, 0x1d, 0x03, 0x34, 0x7a, 0x6e, 0x3b, 0xcd, 0xf7, 0x82, 0x12, 0x3c, 0xe9, 0x4c, 0x70,
    0x38, 0x64, 0x73, 0x6b, 0x25, 0x30, 0xa0, 0x66, 0x10, 0xab, 0x99, 0x08, 0xba, 0x22, 0x03, 0x8a,
    0x66, 0xd4, 0x9c, 0x99, 0xe6, 0x0d, 0x43, 0x1d, 0x53, 0x84, 0x77, 0x39, 0xbe, 0x0e, 0xc5, 0xc3,
    0x41, 0xba, 0xfd, 0x5b, 0xcb, 0xaa, 0xe5, 0x8b, 0x1e, 0x49, 0x66, 0xdb, 0xa7, 0xf9, 0x3f, 0x5e,
    0xd8, 0xe9, 0x1f, 0x2d, 0x08, 0xf3, 0x2e, 0x3a, 0x09, 0x49, 0x37, 0xd9, 0x23, 0x7c, 0xd7, 0xc5,
    0x5c, 0x90, 0x1f, 0x64, 0x27, 0x82, 0x17, 0x16, 0x43, 0xe8, 0x27, 0x48, 0x0d, 0xaf, 0xb1, 0xb7,
    0x33, 0x72, 0x4d, 0x4d, 0x77, 0x82, 0x3a, 0x1d, 0xa2, 0xe4, 0x0b, 0x96, 0x20, 0xcb, 0x42, 0xb4,
    0x07, 0x71, 0x7a, 0x41, 0x35, 0x6a, 0xcd, 0x88, 0xcb, 0x74, 0x48, 0x48, 0xa0, 0xc6, 0xb7, 0x5b,
    0x5a, 0x0a, 0xd5, 0x83, 0x89, 0x1f, 0x02, 0x03, 0x01, 0x00, 0x01, 0x02, 0x82, 0x01, 0x00, 0x54,
    0x84, 0xe8, 0xc5, 0x7a, 0x5d, 0x8d, 0xa6, 0x16, 0xf4, 0xe8, 0x3f, 0xe6, 0xf5, 0xbd, 0xf3, 0xb2,
    0x1a, 0x3d, 0x61, 0xd0, 0x43, 0x4c, 0x4d, 0xe0, 0x71, 0x33, 0xfd, 0xeb, 0x41, 0xf5, 0x49, 0x20,
    0x40, 0x4e, 0x78, 0x18, 0xa0, 0xae, 0x8e, 0x16, 0x87, 0x32, 0x20, 0xa6, 0xff, 0x0e, 0x23, 0xe6,
    0xea, 0xb7, 0x60, 0xe6, 0x5f, 0x5a, 0xc1, 0x4e, 0x48, 0xf4, 0x00, 0x34, 0x5d, 0x04, 0x46, 0x68,
    0x2e, 0x78, 0xae, 0xb3, 0x72, 0x98, 0x99, 0xc3, 0x98, 0xc9, 0x78, 0x3b, 0x35, 0xab, 0x49, 0x6a,
    0xdb, 0x38, 0xc4, 0x4d, 0xc8, 0xd3, 0xf6, 0x0e, 0x9c, 0xca, 0x6f, 0x1e, 0xfc, 0x8d, 0x35, 0x60,
    0xec, 0xe8, 0x68, 0xd8, 0xb1, 0x5b, 0x45, 0x79, 0x91, 0xef, 0xe6, 0x2c, 0x68, 0x19, 0xdc, 0xb1,
    0xe9, 0xaa, 0xeb, 0x9e, 0xae, 0x13, 0x67, 0x7f, 0xb6, 0xa6, 0xf1, 0x9a, 0xa1, 0xd2, 0x8a, 0xff,
    0x02, 0xd8, 0xc0, 0x32, 0xb4, 0x10, 0x80, 0x0a, 0x92, 0x7d, 0xf5, 0xba, 0x52, 0xd8, 0x15, 0x33,
    0x81, 0xf0, 0x2a, 0x4a, 0x20, 0x1b, 0x0b, 0x38, 0x10, 0x99, 0x41, 0x2e, 0xac, 0x59, 0xa8, 0x8d,
    0x92, 0x9a, 0xe8, 0x95, 0xbf, 0xe2, 0xe2, 0xe1, 0xa1, 0x4e, 0x84, 0xee, 0xb0, 0xd3, 0x26, 0x7b,
    0xc3, 0x64, 0x47, 0xf8, 0x57, 0x7f, 0x0b, 0x61, 0x37, 0x75, 0x9d, 0x54, 0xda, 0x04, 0x7e, 0xdc,
    0x51, 0xe4, 0x55, 0xb6, 0xa8, 0x2b, 0x87, 0x80, 0xeb, 0xf5, 0x83, 0x2b, 0x7b, 0x26, 0xd1, 0x96,
    0x19, 0x8e, 0xce, 0xd3, 0x3c, 0x24, 0xf2, 0x0d, 0x91, 0x75, 0x02, 0xe5, 0x8a, 0x77, 0xe4, 0x47,
    0x60, 0x8c, 0x6b, 0x48, 0xe4, 0x3d, 0x19, 0xda, 0x72, 0x38, 0x9b, 0x54, 0xa1, 0x99, 0xe9, 0x48,
    0xd7, 0xb6, 0x0c, 0xab, 0x48, 0xc7, 0xea, 0xf5, 0x33, 0x41, 0x8a, 0x31, 0x45, 0x66, 0x2d, 0x02,
    0x81, 0x81, 0x00, 0xf7, 0x5c, 0xfe, 0xd8, 0x08, 0x91, 0x76, 0x61, 0x5d, 0x6a, 0xea, 0xf7, 0xe0,
    0x41, 0x95, 0x4b, 0x5f, 0x79, 0xbd, 0x74, 0x4c, 0xe4, 0xa5, 0xb3, 0x5c, 0xcd, 0xc2, 0x08, 0x53,
    0x01, 0x26, 0xd5, 0x9d, 0x84, 0xf8, 0x63, 0xfd, 0x85, 0x1f, 0x39, 0xe9, 0xc4, 0xa7, 0xb1, 0x8a,
    0xf4, 0x74, 0x07, 0xcb, 0xc8, 0x46, 0x46, 0x40, 0x92, 0xe9, 0xa3, 0x5a, 0x01, 0xdd, 0xf6, 0x96,
    0x5d, 0x6c, 0x18, 0x9f, 0x97, 0xc5, 0xa6, 0x34, 0xab, 0xca, 0x35, 0x07, 0x98, 0x8d, 0x85, 0x2f,
    0xb3, 0xf3, 0x26, 0x65, 0xaa, 0xb2, 0x7b, 0x1d, 0xfd, 0x4c, 0xff, 0x57, 0x24, 0x4c, 0x29, 0x2f,
    0x43, 0x21, 0xb9, 0xfc, 0x92, 0x5a, 0x0f, 0x3d, 0x25, 0xc3, 0xb8, 0x64, 0x01, 0x59, 0x1f, 0x11,
    0x1b, 0x9a, 0xbf, 0x55, 0x74, 0x63, 0x16, 0x49, 0x8f, 0xfb, 0x8b, 0x45, 0x6c, 0xab, 0xf0, 0xeb,
    0x45, 0xc2, 0xbd, 0x02, 0x81, 0x81, 0x00, 0xed, 0x1c, 0x9e, 0x4e, 0xe1, 0x92, 0x7d, 0x08, 0x75,
    0xae, 0xf0, 0x9c, 0x6a, 0xd5, 0x8b, 0xd9, 0xa1, 0xa6, 0x7a, 0xc3, 0x43, 0x28, 0x4e, 0xe9, 0x24,
    0x2f, 0x2c, 0x8f, 0x2b, 0x73, 0x34, 0xc6, 0x73, 0x3f, 0xc1, 0x21, 0xca, 0xc3, 0x59, 0x17, 0x41,
    0x97, 0x8f, 0x80, 0xf9, 0xed, 0x4c, 0x2d, 0x40, 0xe8, 0xc1, 0xaa, 0x86, 0x7b, 0xd4, 0x91, 0x69,
    0xad, 0x5c, 0x91, 0x55, 0xbe, 0x29, 0xfb, 0x84, 0x49, 0x31, 0xe6, 0x40, 0x58, 0x34, 0x76, 0x21,
    0x0c, 0x1f, 0x31, 0x78, 0x0e, 0xd8, 0x10, 0x4f, 0xf1, 0x89, 0xd9, 0xd3, 0x3b, 0x32, 0x22, 0x98,
    0x9e, 0x68, 0x47, 0xa5, 0x1b, 0x6f, 0xcb, 0xd6, 0x76, 0xc8, 0x0d, 0x57, 0x8c, 0x34, 0xf6, 0x5e,
    0xa2, 0xe4, 0x7a, 0x4e, 0x89, 0xb8, 0x85, 0x54, 0xb1, 0x27, 0x9e, 0x32, 0x56, 0x3d, 0xdb, 0x48,
    0x1a, 0xb6, 0x07, 0x09, 0x85, 0x07, 0x0b, 0x02, 0x81, 0x81, 0x00, 0x83, 0xf4, 0x07, 0xbe, 0x16,
    0x54, 0x02, 0x62, 0x4e, 0x03, 0x0a, 0xf4, 0xcf, 0x9c, 0x2c, 0x97, 0xd8, 0x86, 0x88, 0x99, 0xd1,
    0xaa, 0xe6, 0xf9, 0x97, 0x37, 0xeb, 0x99, 0xa5, 0x2d, 0xa8, 0x19, 0xab, 0xbd, 0x93, 0x03, 0x43,
    0xea, 0x0f, 0x8e, 0x45, 0x35, 0xb2, 0x7e, 0xf3, 0x31, 0x13, 0xf4, 0x54, 0xb0, 0xb1, 0x4c, 0x28,
    0x86, 0x36, 0x3b, 0xfd, 0x77, 0xa1, 0x80, 0x39, 0x15, 0xfc, 0xe3, 0xe5, 0xbe, 0x80, 0xa0, 0xf8,
    0xd7, 0xeb, 0x35, 0xfe, 0xa7, 0x52, 0x57, 0x09, 0xeb, 0x64, 0x79, 0xc7, 0x22, 0x17, 0xb3, 0xb5,
    0x7b, 0xb9, 0xe7, 0x3c, 0x05, 0x10, 0xdb, 0xa7, 0x6a, 0x98, 0x43, 0x2e, 0x88, 0xa3, 0xa2, 0x1d,
    0x6c, 0x57, 0xcb, 0xb5, 0x0d, 0x43, 0x0d, 0x5f, 0x82, 0xea, 0x39, 0xc6, 0xcc, 0x1f, 0x4f, 0x74,
    0x4e, 0x6a, 0x51, 0x10, 0xe7, 0xb7, 0x90, 0xfc, 0xf0, 0x69, 0xc1, 0x02, 0x81, 0x81, 0x00, 0xa8,
    0xa3, 0x49, 0x08, 0x8b, 0x30, 0x57, 0x92, 0xf3, 0xb8, 0x27, 0x52, 0xe8, 0x3c, 0xd7, 0x09, 0x43,
    0x0a, 0x17, 0x97, 0xd6, 0xa4, 0xcd, 0x72, 0xcd, 0x94, 0x6b, 0x99, 0xab, 0xea, 0x75, 0x27, 0x8b,
    0x82, 0x55, 0x87, 0x06, 0x21, 0xe7, 0xb4, 0x3d, 0xa7, 0x60, 0x9d, 0xf7, 0xa3, 0x49, 0x21, 0x8a,
    0x5f, 0xc0, 0x95, 0xda, 0xae, 0x29, 0xa1, 0xfe, 0x4a, 0x19, 0x63, 0x18, 0x5b, 0x76, 0x9a, 0x77,
    0x1c, 0x63, 0xcc, 0x02, 0x09, 0x79, 0xce, 0x66, 0x74, 0xab, 0x9e, 0xd0, 0x67, 0xa6, 0x4d, 0xfb,
    0xbd, 0xab, 0x30, 0x6c, 0x26, 0x56, 0xe2, 0xfa, 0x2e, 0xf7, 0xb5, 0xb4, 0xfd, 0x0d, 0x87, 0x29,
    0x12, 0x33, 0xf8, 0x21, 0x43, 0x0b, 0xcc, 0x09, 0xc4, 0xca, 0xc1, 0x1e, 0x28, 0x9f, 0x3e, 0xdc,
    0xdc, 0x5e, 0x74, 0x0a, 0x13, 0x02, 0x4d, 0x7a, 0x3b, 0xdd, 0x28, 0xa6, 0x21, 0xa1, 0xbf, 0x02,
    0x81, 0x81, 0x00, 0x8e, 0x8c, 0x74, 0x5f, 0x40, 0x33, 0x8d, 0xbb, 0x84, 0x75, 0x46, 0x65, 0x09,
    0xdd, 0xa5, 0xf0, 0x3a, 0xcc, 0xce, 0xba, 0xb0, 0x52, 0x0d, 0x0d, 0x9e, 0x49, 0xf3, 0x0c, 0x3a,
    0xff, 0x0a, 0x5e, 0x5d, 0xa1, 0x71, 0xcb, 0xca, 0x42, 0x3b, 0xb3, 0x8b, 0x08, 0x20, 0xe2, 0x0d,
    0x66, 0x7b, 0x4e, 0x00, 0x5e, 0x96, 0xa0, 0xbe, 0x39, 0xc0, 0x4d, 0x33, 0x26, 0x09, 0x58, 0x8a,
    0x6c, 0x90, 0xc6, 0x6d, 0x52, 0x8b, 0x1f, 0x43, 0xab, 0xa1, 0xe7, 0x40, 0xe4, 0xa1, 0xa7, 0xae,
    0x6f, 0xd3, 0xda, 0x03, 0xec, 0xdf, 0x59, 0x1d, 0x95, 0x28, 0x7c, 0xa2, 0x17, 0xbb, 0x6e, 0xf6,
    0x36, 0x4d, 0x1d, 0x8a, 0x4a, 0x57, 0xc4, 0x33, 0x6e, 0x86, 0x9a, 0xa5, 0xdc, 0x68, 0x36, 0x96,
    0xbe, 0xe1, 0x9f, 0x3e, 0x13, 0xc0, 0xc6, 0x72, 0x0c, 0x5f, 0x8a, 0xc4, 0xc0, 0xdb, 0xef, 0x7c,
    0xb5, 0xdc, 0x87,
];

const SAMPLE_AWS_IID_DOC: &[u8] = br#"{
  "accountId" : "123456789012",
  "architecture" : "arm64",
  "availabilityZone" : "us-west-2a",
  "billingProducts" : null,
  "devpayProductCodes" : null,
  "marketplaceProductCodes" : null,
  "imageId" : "ami-0123456789abcdef0",
  "instanceId" : "i-0abc1234def567890",
  "instanceType" : "c7g.large",
  "kernelId" : null,
  "pendingTime" : "2025-05-01T11:55:00Z",
  "privateIp" : "10.0.1.42",
  "ramdiskId" : null,
  "region" : "us-west-2",
  "version" : "2017-09-30"
}"#;

const SAMPLE_NOW: i64 = 1_746_100_800; // 2025-05-01T12:00:00Z

fn test_rsa_keypair() -> RsaKeyPair {
    RsaKeyPair::from_pkcs8(TEST_RSA2048_PKCS8_DER).expect("parse test RSA-2048 PKCS#8")
}

fn test_aws_rsa_attestor(kp: &RsaKeyPair) -> AwsIidAttestor {
    AwsIidAttestor::new(AwsIidConfig {
        trust_domain: "rvisor.internal".into(),
        trust_key: AwsIidTrustKey::RsaPkcs1Sha256(kp.public().as_ref().to_vec()),
        allowed_regions: HashSet::from(["us-west-2".into()]),
        allowed_account_ids: HashSet::from(["123456789012".into()]),
        max_document_age_secs: 600,
        max_future_skew_secs: 30,
    })
    .expect("build AWS attestor")
    .with_clock(|| SAMPLE_NOW)
}

fn rsa_sign_sha256(kp: &RsaKeyPair, msg: &[u8]) -> Vec<u8> {
    let rng = SystemRandom::new();
    let mut sig = vec![0u8; kp.public().modulus_len()];
    kp.sign(&RSA_PKCS1_SHA256, &rng, msg, &mut sig)
        .expect("RSA-SHA256 sign");
    sig
}

fn der_tlv(tag: u8, value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 4 + value.len());
    out.push(tag);
    if value.len() < 0x80 {
        out.push(value.len() as u8);
    } else if value.len() <= 0xff {
        out.push(0x81);
        out.push(value.len() as u8);
    } else {
        out.push(0x82);
        out.push((value.len() >> 8) as u8);
        out.push(value.len() as u8);
    }
    out.extend_from_slice(value);
    out
}

fn ber_indef_tlv(tag: u8, value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + value.len() + 2);
    out.push(tag);
    out.push(0x80);
    out.extend_from_slice(value);
    out.push(0x00);
    out.push(0x00);
    out
}

fn der_alg_id(oid: &[u8], with_null: bool) -> Vec<u8> {
    let mut body = der_tlv(0x06, oid);
    if with_null {
        body.extend_from_slice(&[0x05, 0x00]);
    }
    der_tlv(0x30, &body)
}

fn der_attr(oid: &[u8], value_tlv: &[u8]) -> Vec<u8> {
    let mut body = der_tlv(0x06, oid);
    body.extend_from_slice(&der_tlv(0x31, value_tlv));
    der_tlv(0x30, &body)
}

struct CmsBuildOpts<'a> {
    attached_doc: Option<&'a [u8]>,
    indefinite_containers: bool,
    indefinite_signed_attrs: bool,
    include_signed_attrs: bool,
    include_message_digest: bool,
    content_type_attr_oid: &'a [u8],
    digest_alg_oid: &'a [u8],
    sig_alg_oid: &'a [u8],
    include_optional_certs_crls_unsigned: bool,
}

impl<'a> Default for CmsBuildOpts<'a> {
    fn default() -> Self {
        Self {
            attached_doc: Some(SAMPLE_AWS_IID_DOC),
            indefinite_containers: true,
            indefinite_signed_attrs: false,
            include_signed_attrs: true,
            include_message_digest: true,
            content_type_attr_oid: &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01],
            digest_alg_oid: &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01],
            sig_alg_oid: &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b],
            include_optional_certs_crls_unsigned: false,
        }
    }
}

/// Builds a real BER/DER CMS/PKCS#7 `SignedData` payload signed by `kp`,
/// mirroring the live AWS EC2 `/latest/dynamic/instance-identity/rsa2048` wire format.
fn build_cms_signed_data(
    kp: &RsaKeyPair,
    doc_for_digest: &[u8],
    opts: &CmsBuildOpts<'_>,
) -> Vec<u8> {
    const OID_PKCS7_DATA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01];
    const OID_PKCS7_SIGNED_DATA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02];
    const OID_ATTR_CONTENT_TYPE: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x03];
    const OID_ATTR_MESSAGE_DIGEST: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x04];
    const OID_ATTR_SIGNING_TIME: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x05];
    const OID_ATTR_CMS_ALG_PROTECTION: &[u8] =
        &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x34];

    let wrap = |tag: u8, body: &[u8]| -> Vec<u8> {
        if opts.indefinite_containers {
            ber_indef_tlv(tag, body)
        } else {
            der_tlv(tag, body)
        }
    };

    // 1. encapContentInfo
    let mut eci_body = der_tlv(0x06, OID_PKCS7_DATA);
    if let Some(attached) = opts.attached_doc {
        // Live AWS EC2 wraps the primitive 0x04 OCTET STRING inside a constructed
        // indefinite-length 0x24 OCTET STRING (split into 2 chunks to exercise concat too).
        let mid = attached.len() / 2;
        let mut octet_chunks = der_tlv(0x04, &attached[..mid]);
        octet_chunks.extend_from_slice(&der_tlv(0x04, &attached[mid..]));
        let econtent_octet = if opts.indefinite_containers {
            ber_indef_tlv(0x24, &octet_chunks)
        } else {
            der_tlv(0x04, attached)
        };
        eci_body.extend_from_slice(&wrap(0xa0, &econtent_octet));
    }
    let eci = wrap(0x30, &eci_body);

    // 2. SignerInfo
    let mut si_body = Vec::new();
    // version = 1
    si_body.extend_from_slice(&der_tlv(0x02, &[0x01]));
    // sid: IssuerAndSerialNumber SEQUENCE { issuer SEQUENCE {}, serial INTEGER 1 }
    let mut ias = der_tlv(0x30, &[]);
    ias.extend_from_slice(&der_tlv(0x02, &[0x01]));
    si_body.extend_from_slice(&der_tlv(0x30, &ias));
    // digestAlgorithm
    let digest_alg = der_alg_id(opts.digest_alg_oid, true);
    si_body.extend_from_slice(&digest_alg);

    // signedAttrs (optional)
    let signature_bytes = if opts.include_signed_attrs {
        let mut sa_content = Vec::new();
        // contentType
        sa_content.extend_from_slice(&der_attr(
            OID_ATTR_CONTENT_TYPE,
            &der_tlv(0x06, opts.content_type_attr_oid),
        ));
        // signingTime (UTCTime)
        sa_content.extend_from_slice(&der_attr(
            OID_ATTR_SIGNING_TIME,
            &der_tlv(0x17, b"250501115500Z"),
        ));
        // messageDigest
        if opts.include_message_digest {
            let d = digest(&SHA256, doc_for_digest);
            sa_content.extend_from_slice(&der_attr(
                OID_ATTR_MESSAGE_DIGEST,
                &der_tlv(0x04, d.as_ref()),
            ));
        }
        // cmsAlgorithmProtection (present in real AWS EC2 rsa2048 responses)
        let mut cap_body = der_alg_id(opts.digest_alg_oid, true);
        cap_body.extend_from_slice(&der_tlv(0xa1, &der_alg_id(opts.sig_alg_oid, true)));
        sa_content.extend_from_slice(&der_attr(
            OID_ATTR_CMS_ALG_PROTECTION,
            &der_tlv(0x30, &cap_body),
        ));

        // RFC 5652 §5.4: sign EXPLICIT SET OF (0x31) DER over signedAttrs contents
        let to_sign = der_tlv(0x31, &sa_content);
        let sig = rsa_sign_sha256(kp, &to_sign);

        if opts.indefinite_signed_attrs {
            si_body.extend_from_slice(&ber_indef_tlv(0xa0, &sa_content));
        } else {
            si_body.extend_from_slice(&der_tlv(0xa0, &sa_content));
        }
        sig
    } else {
        rsa_sign_sha256(kp, doc_for_digest)
    };

    // signatureAlgorithm
    si_body.extend_from_slice(&der_alg_id(opts.sig_alg_oid, true));
    // signature (OCTET STRING)
    si_body.extend_from_slice(&der_tlv(0x04, &signature_bytes));
    // optional unsignedAttrs [1] IMPLICIT
    if opts.include_optional_certs_crls_unsigned {
        si_body.extend_from_slice(&der_tlv(0xa1, &der_tlv(0x30, &[])));
    }
    let signer_info = der_tlv(0x30, &si_body);

    // 3. SignedData
    let mut sd_body = Vec::new();
    sd_body.extend_from_slice(&der_tlv(0x02, &[0x01])); // version = 1
    sd_body.extend_from_slice(&der_tlv(0x31, &digest_alg)); // digestAlgorithms
    sd_body.extend_from_slice(&eci); // encapContentInfo
    if opts.include_optional_certs_crls_unsigned {
        // Optional [0] certificates and [1] crls (dummy SEQUENCEs to verify skip)
        sd_body.extend_from_slice(&der_tlv(0xa0, &der_tlv(0x30, &[0x05, 0x00])));
        sd_body.extend_from_slice(&der_tlv(0xa1, &der_tlv(0x30, &[0x05, 0x00])));
    }
    sd_body.extend_from_slice(&der_tlv(0x31, &signer_info)); // signerInfos
    let signed_data = wrap(0x30, &sd_body);

    // 4. ContentInfo
    let mut ci_body = der_tlv(0x06, OID_PKCS7_SIGNED_DATA);
    ci_body.extend_from_slice(&wrap(0xa0, &signed_data));
    wrap(0x30, &ci_body)
}

#[test]
fn bare_metal_attest_i64_min_timestamp_does_not_panic() {
    let attestor = BareMetalKeyAttestor::new(300).with_clock(|| 1_700_000_000);
    let evidence = BareMetalEvidence {
        host_id: "host-1".into(),
        timestamp_unix_secs: i64::MIN,
        nonce: [0u8; 16],
        signature: [0u8; 64],
    }
    .encode()
    .expect("encode evidence");

    let err = attestor
        .attest(&evidence)
        .expect_err("i64::MIN timestamp must fail freshness check");
    assert!(
        matches!(err, AttestationError::InvalidEvidence(_)),
        "expected InvalidEvidence, got {err:?}"
    );
}

#[test]
fn aws_iid_indefinite_ber_cms_rsa2048_attests_into_valid_leaf_svid() {
    let kp = test_rsa_keypair();
    let attestor = test_aws_rsa_attestor(&kp);

    let mut opts = CmsBuildOpts {
        include_optional_certs_crls_unsigned: true,
        ..Default::default()
    };
    let cms_sig = build_cms_signed_data(&kp, SAMPLE_AWS_IID_DOC, &opts);
    // Real AWS EC2 rsa2048 payloads are ~1,099-1,100 bytes (> old MAX_AWS_IID_SIG_LEN=1024).
    let cms_sig = if cms_sig.len() <= 1024 {
        let mut big_doc = SAMPLE_AWS_IID_DOC.to_vec();
        let insert_pos = big_doc.len() - 1;
        let extra = format!(
            ",\n  \"padding\" : \"{}\"\n",
            "a".repeat(1050 - cms_sig.len())
        );
        big_doc.splice(insert_pos..insert_pos, extra.bytes());
        opts.attached_doc = Some(&big_doc);
        let sig = build_cms_signed_data(&kp, &big_doc, &opts);
        assert!(
            sig.len() > 1024 && sig.len() <= MAX_AWS_IID_SIG_LEN,
            "expected CMS payload > 1024 bytes, got {}",
            sig.len()
        );
        let ev = AwsIidEvidence {
            document_json: big_doc,
            signature: sig,
        }
        .encode()
        .expect("encode >1024B CMS AWS IID evidence");
        let svid_id = attestor
            .attest(&ev)
            .expect("live AWS EC2 BER CMS SignedData must attest");
        assert_eq!(
            svid_id.to_spiffe_uri(),
            "spiffe://rvisor.internal/region/us-west-2/worker/i-0abc1234def567890"
        );

        // Issue a real leaf SVID from TwoLoopAuthority for the attested identity
        let auth = TwoLoopAuthority::new(
            "rvisor.internal",
            SAMPLE_NOW - 60,
            DEFAULT_ROOT_TTL_SECS,
            DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .expect("bootstrap authority");
        let leaf = auth
            .issue_leaf(&svid_id, SAMPLE_NOW - 60, DEFAULT_LEAF_TTL_SECS)
            .expect("issue leaf SVID");
        let bundle = auth.trust_bundle_store().current();
        let inters: Vec<&[u8]> = leaf.cert_chain_der[1..]
            .iter()
            .map(|c| c.as_ref())
            .collect();
        let verified_id = bundle
            .verify_leaf_chain(leaf.cert_chain_der[0].as_ref(), &inters, SAMPLE_NOW)
            .expect("verify issued leaf SVID");
        assert_eq!(verified_id, svid_id);
        return;
    } else {
        cms_sig
    };

    let ev = AwsIidEvidence {
        document_json: SAMPLE_AWS_IID_DOC.to_vec(),
        signature: cms_sig,
    }
    .encode()
    .expect("encode CMS evidence");
    let svid_id = attestor.attest(&ev).expect("attest CMS");
    assert_eq!(
        svid_id.to_spiffe_uri(),
        "spiffe://rvisor.internal/region/us-west-2/worker/i-0abc1234def567890"
    );
}

#[test]
fn aws_iid_detached_cms_and_no_signed_attrs_and_raw_rsa_all_attest() {
    let kp = test_rsa_keypair();
    let attestor = test_aws_rsa_attestor(&kp);
    let expected = "spiffe://rvisor.internal/region/us-west-2/worker/i-0abc1234def567890";

    // 1. Detached CMS SignedData (no eContent, definite DER, rsaEncryption OID)
    let detached_opts = CmsBuildOpts {
        attached_doc: None,
        indefinite_containers: false,
        indefinite_signed_attrs: true,
        sig_alg_oid: &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01], // rsaEncryption
        ..Default::default()
    };
    let detached_sig = build_cms_signed_data(&kp, SAMPLE_AWS_IID_DOC, &detached_opts);
    let ev = AwsIidEvidence {
        document_json: SAMPLE_AWS_IID_DOC.to_vec(),
        signature: detached_sig,
    }
    .encode()
    .expect("encode detached CMS");
    assert_eq!(attestor.attest(&ev).unwrap().to_spiffe_uri(), expected);

    // 2. CMS SignedData without signedAttrs (signature directly over document_json)
    let no_attrs_opts = CmsBuildOpts {
        attached_doc: None,
        indefinite_containers: false,
        include_signed_attrs: false,
        ..Default::default()
    };
    let no_attrs_sig = build_cms_signed_data(&kp, SAMPLE_AWS_IID_DOC, &no_attrs_opts);
    let ev = AwsIidEvidence {
        document_json: SAMPLE_AWS_IID_DOC.to_vec(),
        signature: no_attrs_sig,
    }
    .encode()
    .expect("encode no-signedAttrs CMS");
    assert_eq!(attestor.attest(&ev).unwrap().to_spiffe_uri(), expected);

    // 3. Raw 256-byte PKCS#1 RSA-2048 signature (backward compatibility)
    let raw_sig = rsa_sign_sha256(&kp, SAMPLE_AWS_IID_DOC);
    assert_eq!(raw_sig.len(), 256);
    let ev = AwsIidEvidence {
        document_json: SAMPLE_AWS_IID_DOC.to_vec(),
        signature: raw_sig,
    }
    .encode()
    .expect("encode raw RSA signature");
    assert_eq!(attestor.attest(&ev).unwrap().to_spiffe_uri(), expected);
}

#[test]
fn aws_iid_cms_rejects_tampering_and_attribute_and_econtent_mismatches() {
    let kp = test_rsa_keypair();
    let attestor = test_aws_rsa_attestor(&kp);

    // 1. Tampered document_json (messageDigest mismatch) on detached CMS
    let detached_sig = build_cms_signed_data(
        &kp,
        SAMPLE_AWS_IID_DOC,
        &CmsBuildOpts {
            attached_doc: None,
            ..Default::default()
        },
    );
    let mut tampered_doc = SAMPLE_AWS_IID_DOC.to_vec();
    tampered_doc.push(b' ');
    let ev = AwsIidEvidence {
        document_json: tampered_doc,
        signature: detached_sig,
    }
    .encode()
    .unwrap();
    assert!(matches!(
        attestor.attest(&ev),
        Err(AttestationError::InvalidEvidence(_))
    ));

    // 2. Tampered signedAttrs (RSA signature mismatch): flip a byte inside signingTime value
    let mut cms_sig = build_cms_signed_data(&kp, SAMPLE_AWS_IID_DOC, &CmsBuildOpts::default());
    let ts_pos = cms_sig
        .windows(b"250501115500Z".len())
        .position(|w| w == b"250501115500Z")
        .expect("signingTime present in CMS");
    cms_sig[ts_pos] = b'3';
    let ev = AwsIidEvidence {
        document_json: SAMPLE_AWS_IID_DOC.to_vec(),
        signature: cms_sig,
    }
    .encode()
    .unwrap();
    assert!(matches!(
        attestor.attest(&ev),
        Err(AttestationError::InvalidEvidence(_))
    ));

    // 3. Mismatched attached eContent vs document_json (even if digest matches document_json)
    let other_doc = br#"{"accountId":"123456789012","instanceId":"i-00000000000000000","pendingTime":"2025-05-01T11:55:00Z","region":"us-west-2"}"#;
    let mismatched_econtent_sig = build_cms_signed_data(
        &kp,
        SAMPLE_AWS_IID_DOC,
        &CmsBuildOpts {
            attached_doc: Some(other_doc),
            ..Default::default()
        },
    );
    let ev = AwsIidEvidence {
        document_json: SAMPLE_AWS_IID_DOC.to_vec(),
        signature: mismatched_econtent_sig,
    }
    .encode()
    .unwrap();
    assert!(matches!(
        attestor.attest(&ev),
        Err(AttestationError::InvalidEvidence(_))
    ));

    // 4. Missing messageDigest in signedAttrs
    let missing_md_sig = build_cms_signed_data(
        &kp,
        SAMPLE_AWS_IID_DOC,
        &CmsBuildOpts {
            attached_doc: None,
            include_message_digest: false,
            ..Default::default()
        },
    );
    let ev = AwsIidEvidence {
        document_json: SAMPLE_AWS_IID_DOC.to_vec(),
        signature: missing_md_sig,
    }
    .encode()
    .unwrap();
    assert!(matches!(
        attestor.attest(&ev),
        Err(AttestationError::InvalidEvidence(_))
    ));

    // 5. Wrong contentType in signedAttrs (pkcs7-signedData instead of pkcs7-data)
    let wrong_ct_sig = build_cms_signed_data(
        &kp,
        SAMPLE_AWS_IID_DOC,
        &CmsBuildOpts {
            attached_doc: None,
            content_type_attr_oid: &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02],
            ..Default::default()
        },
    );
    let ev = AwsIidEvidence {
        document_json: SAMPLE_AWS_IID_DOC.to_vec(),
        signature: wrong_ct_sig,
    }
    .encode()
    .unwrap();
    assert!(matches!(
        attestor.attest(&ev),
        Err(AttestationError::InvalidEvidence(_))
    ));
}

#[test]
fn aws_iid_cms_rejects_malformed_ber_non_sha256_and_oversized_without_panicking() {
    let kp = test_rsa_keypair();
    let attestor = test_aws_rsa_attestor(&kp);

    // 1. Non-sha256 digest algorithm (SHA-1 OID 1.3.14.3.2.26)
    let sha1_sig = build_cms_signed_data(
        &kp,
        SAMPLE_AWS_IID_DOC,
        &CmsBuildOpts {
            attached_doc: None,
            digest_alg_oid: &[0x2b, 0x0e, 0x03, 0x02, 0x1a],
            ..Default::default()
        },
    );
    let ev = AwsIidEvidence {
        document_json: SAMPLE_AWS_IID_DOC.to_vec(),
        signature: sha1_sig,
    }
    .encode()
    .unwrap();
    assert!(matches!(
        attestor.attest(&ev),
        Err(AttestationError::InvalidEvidence(_))
    ));

    // 2. Valid CMS truncated at every possible prefix length must return InvalidEvidence (never panic)
    let valid_cms = build_cms_signed_data(&kp, SAMPLE_AWS_IID_DOC, &CmsBuildOpts::default());
    for trunc_len in [1, 2, 5, 16, 48, 128, valid_cms.len() - 1] {
        let ev = AwsIidEvidence {
            document_json: SAMPLE_AWS_IID_DOC.to_vec(),
            signature: valid_cms[..trunc_len].to_vec(),
        }
        .encode()
        .unwrap();
        assert!(
            matches!(
                attestor.attest(&ev),
                Err(AttestationError::InvalidEvidence(_))
            ),
            "truncated length {trunc_len} must fail cleanly"
        );
    }

    // 3. Unclosed indefinite-length container & pathological BER inputs
    let malformed_cases: &[&[u8]] = &[
        &[0x30, 0x80],                               // unclosed indefinite SEQUENCE
        &[0x30, 0x80, 0x06, 0x01, 0x01],             // unclosed with child
        &[0x30, 0x02, 0x04, 0x80],                   // indefinite on primitive OCTET STRING
        &[0x30, 0x85, 0x01, 0x02, 0x03, 0x04, 0x05], // 5-byte length > cap
        &[0x30, 0xff, 0x00, 0x00],                   // reserved 0xff length byte
        &[0x30; 40],                                 // deep nesting / garbage
    ];
    for &bad in malformed_cases {
        let ev = AwsIidEvidence {
            document_json: SAMPLE_AWS_IID_DOC.to_vec(),
            signature: bad.to_vec(),
        }
        .encode()
        .unwrap();
        assert!(
            matches!(
                attestor.attest(&ev),
                Err(AttestationError::InvalidEvidence(_))
            ),
            "malformed BER {bad:02x?} must fail cleanly"
        );
    }

    // 4. Deeply nested indefinite SEQUENCEs exceeding MAX_BER_DEPTH (never stack overflow)
    let mut deep = Vec::new();
    for _ in 0..32 {
        deep.extend_from_slice(&[0x30, 0x80]);
    }
    for _ in 0..32 {
        deep.extend_from_slice(&[0x00, 0x00]);
    }
    let ev = AwsIidEvidence {
        document_json: SAMPLE_AWS_IID_DOC.to_vec(),
        signature: deep,
    }
    .encode()
    .unwrap();
    assert!(matches!(
        attestor.attest(&ev),
        Err(AttestationError::InvalidEvidence(_))
    ));

    // 5. Signature length > MAX_AWS_IID_SIG_LEN (4096) rejected by encode & decode
    let oversized = AwsIidEvidence {
        document_json: SAMPLE_AWS_IID_DOC.to_vec(),
        signature: vec![0x30; MAX_AWS_IID_SIG_LEN + 1],
    };
    assert!(matches!(
        oversized.encode(),
        Err(AttestationError::InvalidEvidence(_))
    ));
}

#[test]
fn duplicate_json_keys_rejected_across_nesting_and_unicode_escapes() {
    use crate::gcp_attest::reject_duplicate_json_keys;

    assert!(reject_duplicate_json_keys(r#"{"a":1,"b":{"a":2,"c":[1,{"a":3}]}}"#).is_ok());
    assert!(reject_duplicate_json_keys(r#"{"alg":"EdDSA","alg":"none"}"#).is_err());
    assert!(reject_duplicate_json_keys(r#"{"sub":"good","\u0073ub":"evil"}"#).is_err());
    assert!(
        reject_duplicate_json_keys(r#"{"google":{"compute_engine":{"zone":"a","zone":"b"}}}"#)
            .is_err()
    );
}
