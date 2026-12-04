use super::list::parse_list_objects_v2_xml;
use super::write::build_complete_multipart_xml;
use super::*;

#[test]
fn validate_prefix_within_grant_enforces_containment() {
    assert_eq!(
        validate_prefix_within_grant("datasets/v1/", "").unwrap(),
        "datasets/v1/"
    );
    assert_eq!(
        validate_prefix_within_grant("datasets/v1/", "datasets/v1").unwrap(),
        "datasets/v1/"
    );
    assert_eq!(
        validate_prefix_within_grant("datasets/v1/", "datasets/v1/sub/").unwrap(),
        "datasets/v1/sub/"
    );
    assert_eq!(
        validate_prefix_within_grant("datasets/v1", "datasets/v1/sub").unwrap(),
        "datasets/v1/sub"
    );
    assert_eq!(
        validate_prefix_within_grant("", "any/dir/").unwrap(),
        "any/dir/"
    );

    for bad in [
        "datasets/v1_other/",
        "datasets/v2/",
        "other/",
        "../datasets/v1/",
        "datasets/v1/../v2/",
        "/datasets/v1/",
        "datasets/v1/%2e%2e/v2/",
        "datasets/v1/a?b",
        "datasets/v1/a#b",
        "datasets/v1/a\\b",
    ] {
        assert!(
            validate_prefix_within_grant("datasets/v1/", bad).is_err(),
            "expected list prefix {bad:?} to be rejected"
        );
    }
}

#[test]
fn parse_list_objects_v2_xml_parses_entries_and_common_prefixes() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult>
  <Name>demo</Name>
  <Prefix>data/</Prefix>
  <IsTruncated>true</IsTruncated>
  <NextContinuationToken>tok-2</NextContinuationToken>
  <Contents>
    <Key>data/file1.bin</Key>
    <LastModified>2026-01-02T03:04:05.000Z</LastModified>
    <ETag>&quot;abc123&quot;</ETag>
    <Size>4096</Size>
  </Contents>
  <Contents>
    <Key>outside/secret.bin</Key>
    <Size>99</Size>
  </Contents>
  <CommonPrefixes>
    <Prefix>data/sub/</Prefix>
  </CommonPrefixes>
  <CommonPrefixes>
    <Prefix>outside/dir/</Prefix>
  </CommonPrefixes>
</ListBucketResult>"#;

    let page = parse_list_objects_v2_xml(xml, "data/").unwrap();
    assert!(page.is_truncated);
    assert_eq!(page.next_continuation_token.as_deref(), Some("tok-2"));
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].key, "data/file1.bin");
    assert_eq!(page.entries[0].size, 4096);
    assert_eq!(page.entries[0].etag.as_deref(), Some("abc123"));
    assert!(page.entries[0].last_modified_unix_ms.is_some());
    assert_eq!(page.common_prefixes, vec!["data/sub/".to_owned()]);
}

#[test]
fn complete_multipart_xml_quotes_and_escapes_etags() {
    let xml = build_complete_multipart_xml(&[(1, "etag1".to_owned()), (2, "\"etag2\"".to_owned())]);
    assert_eq!(
        xml,
        "<CompleteMultipartUpload>\
         <Part><PartNumber>1</PartNumber><ETag>&quot;etag1&quot;</ETag></Part>\
         <Part><PartNumber>2</PartNumber><ETag>&quot;etag2&quot;</ETag></Part>\
         </CompleteMultipartUpload>"
    );
}
