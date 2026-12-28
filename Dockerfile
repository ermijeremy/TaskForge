# Build the locked Linux binary on the supported host before running Compose.
FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c
COPY --chmod=0555 target/debug/taskforge-api /usr/local/bin/taskforge-api
USER 65534:65534
ENTRYPOINT ["/usr/local/bin/taskforge-api"]
