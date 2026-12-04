use super::*;

#[test]
fn variable_expansion_posix_forms() {
    let mut vars = BTreeMap::new();
    vars.insert("SET".into(), "val".into());
    vars.insert("EMPTY".into(), String::new());
    vars.insert("ALT".into(), "fallback".into());

    assert_eq!(expand_word("$SET", &vars, '\\').unwrap(), "val");
    assert_eq!(expand_word("${SET}", &vars, '\\').unwrap(), "val");
    assert_eq!(expand_word("${UNSET}", &vars, '\\').unwrap(), "");
    assert_eq!(expand_word("${SET:-def}", &vars, '\\').unwrap(), "val");
    assert_eq!(expand_word("${EMPTY:-def}", &vars, '\\').unwrap(), "def");
    assert_eq!(expand_word("${UNSET:-def}", &vars, '\\').unwrap(), "def");
    assert_eq!(expand_word("${EMPTY-def}", &vars, '\\').unwrap(), "");
    assert_eq!(expand_word("${UNSET-def}", &vars, '\\').unwrap(), "def");
    assert_eq!(expand_word("${SET:+yes}", &vars, '\\').unwrap(), "yes");
    assert_eq!(expand_word("${EMPTY:+yes}", &vars, '\\').unwrap(), "");
    assert_eq!(expand_word("${UNSET:+yes}", &vars, '\\').unwrap(), "");
    assert_eq!(expand_word("${EMPTY+yes}", &vars, '\\').unwrap(), "yes");
    assert_eq!(expand_word("${UNSET+yes}", &vars, '\\').unwrap(), "");
    assert_eq!(
        expand_word("${UNSET:-${ALT}}", &vars, '\\').unwrap(),
        "fallback"
    );
    // Single vs double quotes and escapes
    assert_eq!(expand_word("'$SET'", &vars, '\\').unwrap(), "$SET");
    assert_eq!(expand_word("\"$SET\"", &vars, '\\').unwrap(), "val");
    assert_eq!(expand_word("\\$SET", &vars, '\\').unwrap(), "$SET");
    assert_eq!(expand_word("`$SET", &vars, '`').unwrap(), "$SET");
    assert!(expand_word("${UNCLOSED", &vars, '\\').is_err());
}

#[test]
fn dockerignore_semantics_match_buildkit() {
    let ignore = DockerIgnore::parse(
        r#"
# comment at col 0
*.log
!important.log
build/
!build/keep.txt
**/tmp/**
**/*.bak
secret/[a-c]?.txt
"#,
    )
    .unwrap();

    assert!(ignore.is_ignored("app.log"));
    assert!(!ignore.is_ignored("sub/app.log")); // rooted, not recursive!
    assert!(!ignore.is_ignored("important.log"));
    assert!(ignore.is_ignored("build"));
    assert!(ignore.is_ignored("build/out.o"));
    assert!(!ignore.is_ignored("build/keep.txt"));
    assert!(!ignore.can_prune_dir("build")); // negation beneath build!
    assert!(ignore.is_ignored("a/tmp/foo/bar"));
    assert!(ignore.is_ignored("tmp/x"));
    assert!(ignore.is_ignored("foo.bak"));
    assert!(ignore.is_ignored("a/b/foo.bak"));
    assert!(ignore.is_ignored("secret/a1.txt"));
    assert!(!ignore.is_ignored("secret/d1.txt"));
    assert!(!ignore.is_ignored("src/main.rs"));
}

#[test]
fn dockerignore_star_with_negations() {
    let ignore = DockerIgnore::parse(
        r#"
*
!src/
!src/**
src/local.env
"#,
    )
    .unwrap();

    assert!(ignore.is_ignored("README.md"));
    assert!(!ignore.is_ignored("src"));
    assert!(!ignore.is_ignored("src/lib.rs"));
    assert!(!ignore.is_ignored("src/sub/mod.rs"));
    assert!(ignore.is_ignored("src/local.env"));
}

#[test]
fn rejects_invalid_dockerfiles() {
    // Empty / comments only
    assert!(Dockerfile::parse("# just a comment\n").is_err());
    // Instruction before FROM (other than ARG)
    assert!(Dockerfile::parse("ENV A=1\nFROM alpine\n").is_err());
    // Invalid escape directive
    assert!(Dockerfile::parse("# escape=!\nFROM alpine\n").is_err());
    // Duplicate stage name (case-insensitive)
    assert!(Dockerfile::parse("FROM alpine AS Build\nFROM alpine AS build\n").is_err());
    // Unterminated heredoc
    assert!(Dockerfile::parse("FROM alpine\nRUN <<EOF\necho hi\n").is_err());
    // ONBUILD FROM disallowed
    assert!(Dockerfile::parse("FROM alpine\nONBUILD FROM scratch\n").is_err());
    // ONBUILD ONBUILD disallowed
    assert!(Dockerfile::parse("FROM alpine\nONBUILD ONBUILD RUN true\n").is_err());
    // SHELL must be JSON array
    assert!(Dockerfile::parse("FROM alpine\nSHELL /bin/bash -c\n").is_err());
}
