#![forbid(unsafe_code)]

//! Corpus validation suite for `rvisor_image::dockerfile` against 14 realistic real-world
//! Dockerfiles modeled after official OSS images and tricky BuildKit / Docker parser edge cases.

use std::collections::BTreeMap;

use rvisor_image::{
    CommandForm, CopySource, DockerIgnore, Dockerfile, Healthcheck, InstructionKind, StageBase,
    expand_vars, expand_word,
};

// 1. Official-style nginx Dockerfile (Debian base, multi-line RUN with inline comments, LABEL,
//    EXPOSE, STOPSIGNAL, ENTRYPOINT exec, CMD exec).
const DOCKERFILE_NGINX: &str = r#"# syntax=docker/dockerfile:1
FROM debian:bookworm-slim

LABEL maintainer="NGINX Docker Maintainers <docker-maint@nginx.com>" \
      org.opencontainers.image.title="nginx"

ENV NGINX_VERSION   1.27.2
ENV PKG_RELEASE     1~bookworm
ENV DYNPKG_RELEASE  2~bookworm

RUN set -x \
    # create nginx user/group first to ensure consistent IDs
    && groupadd --system --gid 101 nginx \
    && useradd --system --gid nginx --no-create-home --home /nonexistent --comment "nginx user" --shell /bin/false --uid 101 nginx \
    && apt-get update \
    && apt-get install --no-install-recommends --no-install-suggests -y ca-certificates gnupg1 \
    && rm -rf /var/lib/apt/lists/*

COPY docker-entrypoint.sh /
COPY 10-listen-on-ipv6-by-default.sh 20-envsubst-on-templates.sh /docker-entrypoint.d/

ENTRYPOINT ["/docker-entrypoint.sh"]
EXPOSE 80 443/tcp
STOPSIGNAL SIGQUIT
CMD ["nginx", "-g", "daemon off;"]
"#;

// 2. Official-style Python Dockerfile (ENV PATH, LANG, GPG_KEY, PYTHON_VERSION, complex multi-line
//    shell continuations, blank lines inside continuations, CMD ["python3"]).
const DOCKERFILE_PYTHON: &str = r#"FROM buildpack-deps:bookworm

# ensure local python is preferred over distribution python
ENV PATH /usr/local/bin:$PATH

# runtime dependencies
ENV LANG C.UTF-8

RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends \
        libbluetooth-dev \
        tk-dev \
        uuid-dev \
    ; \
    rm -rf /var/lib/apt/lists/*

ENV GPG_KEY=7169605F62C751356D054A26A821E680E5FA671 \
    PYTHON_VERSION=3.12.7 \
    PYTHON_SHA256="24887b92e2afd4a2ac602419ad4b596372f67ac9b077190f4566398265407e86"

RUN set -eux; \
    \
    # blank line and comment inside continuation!

    wget -O python.tar.xz "https://www.python.org/ftp/python/${PYTHON_VERSION}/Python-${PYTHON_VERSION}.tar.xz"; \
    echo "$PYTHON_SHA256 *python.tar.xz" | sha256sum -c -; \
    mkdir -p /usr/src/python; \
    tar --extract --directory /usr/src/python --strip-components=1 --file python.tar.xz; \
    rm python.tar.xz

CMD ["python3"]
"#;

// 3. Official-style Redis Dockerfile (VOLUME, WORKDIR, COPY, ENTRYPOINT, EXPOSE, HEALTHCHECK).
const DOCKERFILE_REDIS: &str = r#"FROM debian:bookworm-slim

RUN groupadd -r -g 999 redis && useradd -r -g redis -u 999 redis

ENV REDIS_VERSION 7.4.1
ENV REDIS_DOWNLOAD_URL http://download.redis.io/releases/redis-7.4.1.tar.gz

RUN mkdir /data && chown redis:redis /data
VOLUME /data
WORKDIR /data

COPY --chmod=755 docker-entrypoint.sh /usr/local/bin/
ENTRYPOINT ["docker-entrypoint.sh"]
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --start-interval=1s --retries=3 \
    CMD ["redis-cli", "ping"]
EXPOSE 6379
CMD ["redis-server"]
"#;

// 4. Official-style Postgres Dockerfile (legacy ENV, VOLUME, STOPSIGNAL, SHELL, USER, HEALTHCHECK shell).
const DOCKERFILE_POSTGRES: &str = r#"FROM debian:bookworm-slim

SHELL ["/bin/bash", "-o", "pipefail", "-c"]

ENV GOSU_VERSION 1.17
ENV PG_MAJOR 17
ENV PGDATA /var/lib/postgresql/data
ENV PATH $PATH:/usr/lib/postgresql/$PG_MAJOR/bin

RUN mkdir -p "$PGDATA" && chown -R postgres:postgres "$PGDATA" && chmod 1777 "$PGDATA"
VOLUME ["/var/lib/postgresql/data"]

COPY docker-entrypoint.sh /usr/local/bin/
ENTRYPOINT ["docker-entrypoint.sh"]
STOPSIGNAL SIGINT
USER postgres:postgres
HEALTHCHECK --interval=10s --timeout=5s --retries=5 CMD pg_isready -U postgres
EXPOSE 5432
CMD ["postgres"]
"#;

// 5. Official-style Node.js Dockerfile (multi-pair ENV, ADD with --checksum, ONBUILD).
const DOCKERFILE_NODE: &str = r#"FROM alpine:3.20

ENV NODE_VERSION=22.9.0 \
    YARN_VERSION=1.22.22

ADD --checksum=sha256:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789 \
    https://nodejs.org/dist/v22.9.0/node-v22.9.0.tar.xz /tmp/node.tar.xz

RUN [ -f /tmp/node.tar.xz ] && echo "shell bracket test, NOT JSON exec!"

ONBUILD COPY package*.json /app/
ONBUILD RUN npm ci --omit=dev

USER node
CMD [ "node" ]
"#;

// 6. Official-style Golang Dockerfile (ENV with paths, WORKDIR, multiple COPY).
const DOCKERFILE_GOLANG: &str = r#"FROM debian:bookworm-slim

ENV GOLANG_VERSION=1.23.2 \
    GOPATH=/go \
    PATH=/go/bin:/usr/local/go/bin:$PATH

RUN mkdir -p "$GOPATH/src" "$GOPATH/bin" && chmod -R 1777 "$GOPATH"
WORKDIR $GOPATH
"#;

// 7. Multi-stage Rust + Alpine build with --mount caches, COPY --from=builder, --chown, --link, scratch runtime.
const DOCKERFILE_RUST_MULTISTAGE: &str = r#"# syntax=docker/dockerfile:1.7
# check=error=true

ARG RUST_VERSION=1.82
ARG TARGET_PLATFORM=linux/amd64

FROM --platform=$TARGET_PLATFORM rust:${RUST_VERSION}-alpine AS builder
ARG RUST_VERSION
ARG PROFILE=release
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    --network=default \
    --security=sandbox \
    cargo build --${PROFILE} && cp target/${PROFILE}/app /out/app

FROM scratch AS runtime
COPY --from=builder --chown=65532:65532 --chmod=0555 --link /out/app /app
USER 65532:65532
ENTRYPOINT ["/app"]
"#;

// 8. Busybox / scratch minimal rootfs + stage-index COPY --from=0 + external image COPY --from=alpine:3.20.
const DOCKERFILE_BUSYBOX_SCRATCH: &str = r#"FROM busybox:1.36 AS base
RUN mkdir -p /rootfs/bin /rootfs/etc

FROM base AS prep
COPY --from=0 /bin/busybox /rootfs/bin/busybox
COPY --from=alpine:3.20 /etc/ssl/certs/ca-certificates.crt /rootfs/etc/ssl/certs/

FROM scratch
COPY --from=prep /rootfs /
CMD ["/bin/busybox", "sh"]
"#;

// 9. BuildKit Heredoc recipes (RUN <<EOF, RUN <<-EOF, RUN <<'EOF', multiple heredocs, COPY <<EOF, COPY <<-script.sh).
const DOCKERFILE_HEREDOCS: &str = "# syntax=docker/dockerfile:1\n\
FROM alpine:3.20\n\
RUN --mount=type=cache,target=/var/cache/apk <<EOF\n\
set -e\n\
apk add --no-cache curl\n\
echo \"installed\"\n\
EOF\n\
RUN <<-'SCRIPT'\n\
\techo \"chomped $LITERAL\"\n\
\tSCRIPT\n\
RUN cat <<EOF1 > /a.txt && cat <<\"EOF2\" > /b.txt\n\
first body\n\
EOF1\n\
second $UNEXPANDED body\n\
EOF2\n\
COPY <<hello.txt <<-'run.sh' /app/\n\
Hello from heredoc!\n\
hello.txt\n\
\t#!/bin/sh\n\
\techo running\n\
\trun.sh\n\
";

// 10. Windows-style backtick escape directive (`# escape=\``) preserving literal backslashes!
const DOCKERFILE_WINDOWS_ESCAPE: &str = "# escape=`\r\n\
FROM mcr.microsoft.com/windows/nanoserver:ltsc2022\r\n\
ENV APP_DIR=\"C:\\Program Files\\MyApp\" `\r\n\
    DATA_DIR=C:\\Data` Files\\Store\r\n\
WORKDIR C:\\App\r\n\
COPY C:\\src\\app.exe ` \r\n\
     C:\\App\\app.exe\r\n\
RUN echo `\"hello`\" && dir C:\\App\r\n\
";

// 11. Global ARG multi-stage FROM resolution (including defaults, `${VAR:-fallback}`, stage chaining).
const DOCKERFILE_GLOBAL_ARGS: &str = r#"ARG REGISTRY=ghcr.io/myorg
ARG BASE_NAME=ubuntu
ARG BASE_TAG=24.04
ARG PLATFORM_OVERRIDE=linux/arm64

FROM --platform=${PLATFORM_OVERRIDE} ${REGISTRY}/${BASE_NAME}:${BASE_TAG} AS stage-one
ARG BASE_TAG
ARG LOCAL_ONLY=hello
ENV TAG_USED=$BASE_TAG

FROM stage-one AS stage-two
ENV NEXT=1
"#;

// 12. Tricky quoting, escaped spaces, JSON COPY with spaces, HEALTHCHECK NONE, ADD --keep-git-dir.
const DOCKERFILE_TRICKY_QUOTING: &str = r#"FROM ubuntu:24.04
ENV SIMPLE=abc \
    QUOTED="hello world" \
    SINGLE='$NOT_EXPANDED' \
    ESCAPED_SP=foo\ bar \
    EMPTY_VAL= \
    HASH_COLOR=#ff00aa
LABEL "com.example.vendor"="ACME Incorporated" \
      com.example.version=1.0.0
COPY ["file with spaces.txt", "another file.txt", "/dest dir/"]
ADD --keep-git-dir=true --chown=1000:1000 --chmod=644 https://github.com/org/repo.git#main /src
HEALTHCHECK NONE
VOLUME /var/log /var/cache
"#;

// 13. UTF-8 BOM + uppercase/mixed-case instructions + directives stop after first comment/blank.
const DOCKERFILE_CASE_AND_DIRECTIVES: &str = "\u{FEFF}# SYNTAX = docker/dockerfile:1\n\
# normal comment ends directives\n\
# escape=`\n\
from alpine:3.20 as Builder\n\
arg FOO=1 BAR=\"two words\" BAZ\n\
workdir /work\n\
run echo line1 \\\n\
    line2\n\
entrypoint echo hi\n\
cmd [\"/bin/sh\"]\n";

// 14. Legacy MAINTAINER + `RUN cat <<\EOF` backslash-escaped heredoc + bash `<<<` here-string & `$((1<<2))` NOT mistaken for heredocs!
const DOCKERFILE_SHELL_TRICKY_REDIRECTS: &str = r#"FROM alpine:3.20
MAINTAINER Legacy Author <legacy@example.com>
RUN echo $((1 << 4)) && cat <<< "here-string not heredoc" && echo "quoted <<FAKE"
RUN cat <<\EOF > /etc/motd
Literal $HOME stays untouched
EOF
"#;

#[test]
fn corpus_01_nginx() {
    let df = Dockerfile::parse(DOCKERFILE_NGINX).expect("parse nginx");
    assert_eq!(df.directives.syntax.as_deref(), Some("docker/dockerfile:1"));
    assert_eq!(df.directives.escape, '\\');
    assert_eq!(df.stages.len(), 1);
    let s = &df.stages[0];
    assert_eq!(s.base, StageBase::Image("debian:bookworm-slim".into()));

    // Verify LABEL multi-line, legacy ENV, RUN with skipped inline comment, multi-source COPY,
    // ENTRYPOINT exec, EXPOSE, STOPSIGNAL, CMD exec.
    assert!(matches!(&s.instructions[0].kind, InstructionKind::Label(kvs) if kvs.len() == 2));
    assert!(matches!(
        &s.instructions[1].kind,
        InstructionKind::Env(kvs) if kvs.len() == 1 && kvs[0].key == "NGINX_VERSION" && kvs[0].value == "1.27.2"
    ));
    let InstructionKind::Run(run) = &s.instructions[4].kind else {
        panic!("expected RUN");
    };
    let CommandForm::Shell(cmd) = &run.command else {
        panic!("expected shell RUN");
    };
    assert!(!cmd.contains("# create nginx"));
    assert!(cmd.contains("groupadd --system --gid 101 nginx"));
    assert!(cmd.contains("rm -rf /var/lib/apt/lists/*"));

    let InstructionKind::Copy(cp2) = &s.instructions[6].kind else {
        panic!("expected COPY");
    };
    assert_eq!(
        cp2.sources,
        vec![
            CopySource::Path("10-listen-on-ipv6-by-default.sh".into()),
            CopySource::Path("20-envsubst-on-templates.sh".into()),
        ]
    );
    assert_eq!(cp2.dest, "/docker-entrypoint.d/");
    assert_eq!(
        s.instructions[7].kind,
        InstructionKind::Entrypoint(CommandForm::Exec(vec!["/docker-entrypoint.sh".into()]))
    );
    assert_eq!(
        s.instructions[8].kind,
        InstructionKind::Expose(vec!["80".into(), "443/tcp".into()])
    );
    assert_eq!(
        s.instructions[9].kind,
        InstructionKind::Stopsignal("SIGQUIT".into())
    );
    assert_eq!(
        s.instructions[10].kind,
        InstructionKind::Cmd(CommandForm::Exec(vec![
            "nginx".into(),
            "-g".into(),
            "daemon off;".into()
        ]))
    );
}

#[test]
fn corpus_02_python() {
    let df = Dockerfile::parse(DOCKERFILE_PYTHON).expect("parse python");
    assert_eq!(df.stages.len(), 1);
    let instrs = &df.stages[0].instructions;
    // Multi-pair ENV with quoted value
    let InstructionKind::Env(envs) = &instrs[3].kind else {
        panic!("expected ENV");
    };
    assert_eq!(envs.len(), 3);
    assert_eq!(envs[1].key, "PYTHON_VERSION");
    assert_eq!(envs[1].value, "3.12.7");
    assert_eq!(envs[2].key, "PYTHON_SHA256");
    assert!(envs[2].value.starts_with("24887b92"));

    // Continuation skipping blank line + comment
    let InstructionKind::Run(run) = &instrs[4].kind else {
        panic!("expected RUN");
    };
    let CommandForm::Shell(cmd) = &run.command else {
        panic!("expected shell RUN");
    };
    assert!(!cmd.contains("blank line and comment"));
    assert!(cmd.contains("wget -O python.tar.xz"));
    assert!(cmd.contains("rm python.tar.xz"));
}

#[test]
fn corpus_03_redis() {
    let df = Dockerfile::parse(DOCKERFILE_REDIS).expect("parse redis");
    let instrs = &df.stages[0].instructions;
    assert!(instrs.iter().any(|i| matches!(
        &i.kind,
        InstructionKind::Healthcheck(Healthcheck::Cmd {
            interval: Some(intv),
            timeout: Some(to),
            start_period: Some(sp),
            start_interval: Some(si),
            retries: Some(3),
            command: CommandForm::Exec(cmd),
        }) if intv == "30s" && to == "3s" && sp == "5s" && si == "1s" && cmd == &["redis-cli", "ping"]
    )));
    assert!(instrs.iter().any(|i| matches!(
        &i.kind,
        InstructionKind::Copy(c) if c.chmod.as_deref() == Some("755")
    )));
}

#[test]
fn corpus_04_postgres() {
    let df = Dockerfile::parse(DOCKERFILE_POSTGRES).expect("parse postgres");
    let instrs = &df.stages[0].instructions;
    assert_eq!(
        instrs[0].kind,
        InstructionKind::Shell(vec![
            "/bin/bash".into(),
            "-o".into(),
            "pipefail".into(),
            "-c".into()
        ])
    );
    assert!(instrs.iter().any(|i| matches!(
        &i.kind,
        InstructionKind::Volume(v) if v == &["/var/lib/postgresql/data"]
    )));
    assert!(instrs.iter().any(|i| matches!(
        &i.kind,
        InstructionKind::User(u) if u == "postgres:postgres"
    )));
    assert!(instrs.iter().any(|i| matches!(
        &i.kind,
        InstructionKind::Healthcheck(Healthcheck::Cmd {
            retries: Some(5),
            command: CommandForm::Shell(cmd),
            ..
        }) if cmd == "pg_isready -U postgres"
    )));
}

#[test]
fn corpus_05_node_shell_bracket_and_onbuild() {
    let df = Dockerfile::parse(DOCKERFILE_NODE).expect("parse node");
    let instrs = &df.stages[0].instructions;
    assert!(matches!(
        &instrs[1].kind,
        InstructionKind::Add(a) if a.checksum.as_deref().unwrap().starts_with("sha256:abcdef")
    ));
    // `RUN [ -f ... ] && ...` MUST parse as Shell, not Exec!
    assert!(matches!(
        &instrs[2].kind,
        InstructionKind::Run(r) if matches!(&r.command, CommandForm::Shell(s) if s.starts_with("[ -f"))
    ));
    assert!(matches!(
        &instrs[3].kind,
        InstructionKind::Onbuild(inner) if matches!(inner.kind, InstructionKind::Copy(_))
    ));
    assert!(matches!(
        &instrs[4].kind,
        InstructionKind::Onbuild(inner) if matches!(inner.kind, InstructionKind::Run(_))
    ));
}

#[test]
fn corpus_06_golang() {
    let df = Dockerfile::parse(DOCKERFILE_GOLANG).expect("parse golang");
    let instrs = &df.stages[0].instructions;
    let InstructionKind::Env(kvs) = &instrs[0].kind else {
        panic!("expected ENV");
    };
    assert_eq!(kvs.len(), 3);
    assert_eq!(kvs[0].key, "GOLANG_VERSION");
    assert_eq!(kvs[1].key, "GOPATH");
    assert_eq!(kvs[2].key, "PATH");
    assert_eq!(instrs[2].kind, InstructionKind::Workdir("$GOPATH".into()));
}

#[test]
fn corpus_07_rust_multistage() {
    let df = Dockerfile::parse(DOCKERFILE_RUST_MULTISTAGE).expect("parse rust multistage");
    assert_eq!(
        df.directives.syntax.as_deref(),
        Some("docker/dockerfile:1.7")
    );
    assert_eq!(df.directives.check.as_deref(), Some("error=true"));
    assert_eq!(df.global_args.len(), 2);
    assert_eq!(df.stages.len(), 2);

    let builder = &df.stages[0];
    assert_eq!(builder.name.as_deref(), Some("builder"));
    assert_eq!(builder.platform.as_deref(), Some("linux/amd64"));
    assert_eq!(builder.base, StageBase::Image("rust:1.82-alpine".into()));
    let InstructionKind::Run(run) = &builder.instructions[5].kind else {
        panic!("expected RUN");
    };
    assert_eq!(run.mounts.len(), 2);
    assert_eq!(run.network.as_deref(), Some("default"));
    assert_eq!(run.security.as_deref(), Some("sandbox"));

    let runtime = &df.stages[1];
    assert_eq!(runtime.base, StageBase::Scratch);
    assert_eq!(runtime.name.as_deref(), Some("runtime"));
    let InstructionKind::Copy(cp) = &runtime.instructions[0].kind else {
        panic!("expected COPY");
    };
    assert_eq!(cp.from.as_deref(), Some("builder"));
    assert_eq!(cp.chown.as_deref(), Some("65532:65532"));
    assert_eq!(cp.chmod.as_deref(), Some("0555"));
    assert!(cp.link);
}

#[test]
fn corpus_08_busybox_scratch_stage_refs() {
    let df = Dockerfile::parse(DOCKERFILE_BUSYBOX_SCRATCH).expect("parse busybox scratch");
    assert_eq!(df.stages.len(), 3);
    assert_eq!(df.stages[0].base, StageBase::Image("busybox:1.36".into()));
    assert_eq!(df.stages[1].base, StageBase::Stage(0));
    assert_eq!(df.stages[2].base, StageBase::Scratch);

    let InstructionKind::Copy(c0) = &df.stages[1].instructions[0].kind else {
        panic!("expected COPY");
    };
    assert_eq!(c0.from.as_deref(), Some("0"));
    let InstructionKind::Copy(c1) = &df.stages[1].instructions[1].kind else {
        panic!("expected COPY");
    };
    assert_eq!(c1.from.as_deref(), Some("alpine:3.20"));
}

#[test]
fn corpus_09_heredocs() {
    let df = Dockerfile::parse(DOCKERFILE_HEREDOCS).expect("parse heredocs");
    let instrs = &df.stages[0].instructions;
    assert_eq!(instrs.len(), 4);

    // 1. RUN --mount=... <<EOF
    let InstructionKind::Run(r0) = &instrs[0].kind else {
        panic!("expected RUN 0");
    };
    assert_eq!(r0.mounts, vec!["type=cache,target=/var/cache/apk"]);
    assert_eq!(r0.heredocs.len(), 1);
    assert_eq!(r0.heredocs[0].name, "EOF");
    assert!(r0.heredocs[0].expand);
    assert!(!r0.heredocs[0].chomp);
    assert_eq!(
        r0.heredocs[0].content,
        "set -e\napk add --no-cache curl\necho \"installed\"\n"
    );

    // 2. RUN <<-'SCRIPT' (chomp tabs, no expand)
    let InstructionKind::Run(r1) = &instrs[1].kind else {
        panic!("expected RUN 1");
    };
    assert_eq!(r1.heredocs.len(), 1);
    assert!(r1.heredocs[0].chomp);
    assert!(!r1.heredocs[0].expand);
    assert_eq!(r1.heredocs[0].content, "echo \"chomped $LITERAL\"\n");

    // 3. Multiple heredocs on one RUN
    let InstructionKind::Run(r2) = &instrs[2].kind else {
        panic!("expected RUN 2");
    };
    assert_eq!(r2.heredocs.len(), 2);
    assert!(r2.heredocs[0].expand);
    assert_eq!(r2.heredocs[0].content, "first body\n");
    assert!(!r2.heredocs[1].expand);
    assert_eq!(r2.heredocs[1].content, "second $UNEXPANDED body\n");

    // 4. COPY with 2 heredocs (one with chomp & single quotes)
    let InstructionKind::Copy(cp) = &instrs[3].kind else {
        panic!("expected COPY");
    };
    assert_eq!(cp.dest, "/app/");
    assert_eq!(cp.sources.len(), 2);
    let CopySource::Heredoc(h0) = &cp.sources[0] else {
        panic!("expected heredoc 0");
    };
    assert_eq!(h0.name, "hello.txt");
    assert_eq!(h0.content, "Hello from heredoc!\n");
    assert!(h0.expand);

    let CopySource::Heredoc(h1) = &cp.sources[1] else {
        panic!("expected heredoc 1");
    };
    assert_eq!(h1.name, "run.sh");
    assert!(h1.chomp);
    assert!(!h1.expand);
    assert_eq!(h1.content, "#!/bin/sh\necho running\n");
}

#[test]
fn corpus_10_windows_backtick_escape() {
    let df = Dockerfile::parse(DOCKERFILE_WINDOWS_ESCAPE).expect("parse windows escape");
    assert_eq!(df.directives.escape, '`');
    let instrs = &df.stages[0].instructions;
    let InstructionKind::Env(kvs) = &instrs[0].kind else {
        panic!("expected ENV");
    };
    assert_eq!(kvs.len(), 2);
    assert_eq!(kvs[0].value, "C:\\Program Files\\MyApp");
    assert_eq!(kvs[1].value, "C:\\Data Files\\Store");
    assert_eq!(instrs[1].kind, InstructionKind::Workdir("C:\\App".into()));
    let InstructionKind::Copy(cp) = &instrs[2].kind else {
        panic!("expected COPY");
    };
    assert_eq!(
        cp.sources,
        vec![CopySource::Path("C:\\src\\app.exe".into())]
    );
    assert_eq!(cp.dest, "C:\\App\\app.exe");
}

#[test]
fn corpus_11_global_args_and_stage_chaining() {
    let df = Dockerfile::parse(DOCKERFILE_GLOBAL_ARGS).expect("parse global args");
    assert_eq!(df.global_args.len(), 4);
    assert_eq!(df.stages.len(), 2);
    assert_eq!(df.stages[0].platform.as_deref(), Some("linux/arm64"));
    assert_eq!(
        df.stages[0].base,
        StageBase::Image("ghcr.io/myorg/ubuntu:24.04".into())
    );
    assert_eq!(df.stages[1].base, StageBase::Stage(0));
}

#[test]
fn corpus_12_tricky_quoting_and_flags() {
    let df = Dockerfile::parse(DOCKERFILE_TRICKY_QUOTING).expect("parse tricky quoting");
    let instrs = &df.stages[0].instructions;

    let InstructionKind::Env(kvs) = &instrs[0].kind else {
        panic!("expected ENV");
    };
    assert_eq!(kvs.len(), 6);
    assert_eq!(kvs[0].value, "abc");
    assert_eq!(kvs[1].value, "hello world");
    assert_eq!(kvs[2].value, "$NOT_EXPANDED");
    assert_eq!(kvs[3].value, "foo bar");
    assert_eq!(kvs[4].value, "");
    assert_eq!(kvs[5].value, "#ff00aa");

    // Verify quote-aware expansion preserves single-quoted `$NOT_EXPANDED` literally!
    let mut vars = BTreeMap::new();
    vars.insert("NOT_EXPANDED".into(), "oops".into());
    assert_eq!(
        expand_word(&kvs[2].raw_value, &vars, '\\').unwrap(),
        "$NOT_EXPANDED"
    );

    let InstructionKind::Copy(cp) = &instrs[2].kind else {
        panic!("expected COPY");
    };
    assert_eq!(
        cp.sources,
        vec![
            CopySource::Path("file with spaces.txt".into()),
            CopySource::Path("another file.txt".into()),
        ]
    );
    assert_eq!(cp.dest, "/dest dir/");

    let InstructionKind::Add(add) = &instrs[3].kind else {
        panic!("expected ADD");
    };
    assert!(add.keep_git_dir);
    assert_eq!(add.chown.as_deref(), Some("1000:1000"));
    assert_eq!(add.chmod.as_deref(), Some("644"));

    assert_eq!(
        instrs[4].kind,
        InstructionKind::Healthcheck(Healthcheck::None)
    );
    assert_eq!(
        instrs[5].kind,
        InstructionKind::Volume(vec!["/var/log".into(), "/var/cache".into()])
    );
}

#[test]
fn corpus_13_bom_case_and_directive_cutoff() {
    let df = Dockerfile::parse(DOCKERFILE_CASE_AND_DIRECTIVES).expect("parse bom/case");
    assert_eq!(df.directives.syntax.as_deref(), Some("docker/dockerfile:1"));
    // `# escape=\`` appeared AFTER a normal comment, so escape MUST stay default `\`!
    assert_eq!(df.directives.escape, '\\');
    assert_eq!(df.stage_by_name("builder").unwrap().index, 0);
    let instrs = &df.stages[0].instructions;
    let InstructionKind::Arg(args) = &instrs[0].kind else {
        panic!("expected ARG");
    };
    assert_eq!(args.len(), 3);
    assert_eq!(args[0].default.as_deref(), Some("1"));
    assert_eq!(args[1].default.as_deref(), Some("two words"));
    assert_eq!(args[2].default, None);
    let InstructionKind::Run(run) = &instrs[2].kind else {
        panic!("expected RUN");
    };
    let CommandForm::Shell(cmd) = &run.command else {
        panic!("expected shell");
    };
    assert!(cmd.contains("line1") && cmd.contains("line2"));
}

#[test]
fn corpus_14_shell_redirects_and_escaped_heredoc() {
    let df = Dockerfile::parse(DOCKERFILE_SHELL_TRICKY_REDIRECTS).expect("parse redirects");
    let instrs = &df.stages[0].instructions;
    assert_eq!(
        instrs[0].kind,
        InstructionKind::Maintainer("Legacy Author <legacy@example.com>".into())
    );
    let InstructionKind::Run(r1) = &instrs[1].kind else {
        panic!("expected RUN 1");
    };
    assert!(r1.heredocs.is_empty());
    let InstructionKind::Run(r2) = &instrs[2].kind else {
        panic!("expected RUN 2");
    };
    assert_eq!(r2.heredocs.len(), 1);
    assert_eq!(r2.heredocs[0].name, "EOF");
    assert!(!r2.heredocs[0].expand);
    assert_eq!(r2.heredocs[0].content, "Literal $HOME stays untouched\n");
}

#[test]
fn dockerignore_real_world_rust_and_node_patterns() {
    let ignore = DockerIgnore::parse(
        r#"
# Build artifacts
target/
**/node_modules
*.swp
**/*.tmp

# Git & secrets
.git
.env*
!.env.example

# Docs except README
docs/**
!docs/README.md
"#,
    )
    .expect("parse dockerignore");

    assert!(ignore.is_ignored("target/debug/rvisor"));
    assert!(ignore.can_prune_dir("target"));
    assert!(ignore.is_ignored("web/node_modules/pkg/index.js"));
    assert!(ignore.is_ignored("node_modules/pkg/index.js"));
    assert!(ignore.is_ignored("foo.swp"));
    assert!(!ignore.is_ignored("sub/foo.swp"));
    assert!(ignore.is_ignored("a/b/c.tmp"));
    assert!(ignore.is_ignored(".git/HEAD"));
    assert!(ignore.is_ignored(".env"));
    assert!(ignore.is_ignored(".env.local"));
    assert!(!ignore.is_ignored(".env.example"));
    assert!(ignore.is_ignored("docs/internal.md"));
    assert!(!ignore.is_ignored("docs/README.md"));
    assert!(!ignore.can_prune_dir("docs"));
    assert!(!ignore.is_ignored("src/main.rs"));
}

#[test]
fn regression_non_ascii_utf8_in_run_comments_nested_arith_and_onbuild_heredocs() {
    // Blocking #1: non-ASCII UTF-8 characters (including escaped multi-byte UTF-8) in RUN must
    // never panic on char boundaries!
    let df = Dockerfile::parse(
        "FROM alpine:3.20\n\
         RUN echo café && echo 日本語\\é && cat <<EOF\n\
         naïve résumé 🚀\n\
         EOF\n\
         RUN echo hi # <<FAKE_COMMENT_HEREDOC\n\
         RUN echo $(( (1 + (2 << 3)) )) && echo ok\n\
         ONBUILD RUN <<DONE\n\
         echo triggered\n\
         DONE\n\
         ONBUILD COPY <<cfg.txt /etc/\n\
         hello onbuild\n\
         cfg.txt\n",
    )
    .expect("parse UTF-8 RUN, comment, nested arith, and ONBUILD heredocs");

    let instrs = &df.stages[0].instructions;
    assert_eq!(instrs.len(), 5);
    let InstructionKind::Run(r0) = &instrs[0].kind else {
        panic!("expected RUN 0");
    };
    assert_eq!(r0.heredocs.len(), 1);
    assert_eq!(r0.heredocs[0].content, "naïve résumé 🚀\n");

    // Trailing `# <<FAKE_COMMENT_HEREDOC` must NOT open a heredoc.
    let InstructionKind::Run(r1) = &instrs[1].kind else {
        panic!("expected RUN 1");
    };
    assert!(r1.heredocs.is_empty());

    // Nested `(` inside `$(( (1 + (2 << 3)) ))` must NOT misdetect `<<` as heredoc.
    let InstructionKind::Run(r2) = &instrs[2].kind else {
        panic!("expected RUN 2");
    };
    assert!(r2.heredocs.is_empty());

    // ONBUILD RUN and ONBUILD COPY heredocs must be captured.
    let InstructionKind::Onbuild(ob_run) = &instrs[3].kind else {
        panic!("expected ONBUILD RUN");
    };
    assert!(matches!(
        &ob_run.kind,
        InstructionKind::Run(r) if r.heredocs.len() == 1 && r.heredocs[0].content == "echo triggered\n"
    ));
    let InstructionKind::Onbuild(ob_cp) = &instrs[4].kind else {
        panic!("expected ONBUILD COPY");
    };
    assert!(matches!(
        &ob_cp.kind,
        InstructionKind::Copy(c) if matches!(&c.sources[0], CopySource::Heredoc(h) if h.name == "cfg.txt" && h.content == "hello onbuild\n")
    ));
}

#[test]
fn regression_apostrophes_expansion_limit_and_global_arg_defaults() {
    // Minor #2: apostrophes inside `${X:-don't}` in expand_vars and double-quoted expand_word.
    let vars = BTreeMap::new();
    assert_eq!(expand_vars("${X:-don't}", &vars, '\\').unwrap(), "don't");
    assert_eq!(
        expand_word("\"${X:-don't}\"", &vars, '\\').unwrap(),
        "don't"
    );

    // Minor #3: legacy ENV / LABEL with unmatched apostrophe.
    let df = Dockerfile::parse(
        "ARG A=base\n\
         ARG B=${A}-derived\n\
         FROM alpine:3.20\n\
         ENV MSG don't panic\n\
         LABEL note it's working\n",
    )
    .expect("parse legacy ENV/LABEL apostrophes");

    // Minor #11: global_arg_defaults sequentially expands defaults matching FROM evaluation.
    let defaults = df.global_arg_defaults();
    assert_eq!(defaults.get("A").map(String::as_str), Some("base"));
    assert_eq!(defaults.get("B").map(String::as_str), Some("base-derived"));

    let instrs = &df.stages[0].instructions;
    assert!(matches!(
        &instrs[0].kind,
        InstructionKind::Env(kvs) if kvs[0].key == "MSG" && kvs[0].value == "don't panic"
    ));
    assert!(matches!(
        &instrs[1].kind,
        InstructionKind::Label(kvs) if kvs[0].key == "note" && kvs[0].value == "it's working"
    ));

    // Minor #4: exponential variable-expansion blowup bounded without OOM.
    let mut big_vars = BTreeMap::new();
    big_vars.insert("BIG".into(), "A".repeat(200_000));
    let huge_expr = "$BIG".repeat(10); // 2 MB > 1 MiB cap
    assert!(expand_vars(&huge_expr, &big_vars, '\\').is_err());
}
