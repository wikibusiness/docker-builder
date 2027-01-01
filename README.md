# imgbuild

Build and push multi-platform container images from Dockerfiles or TOML specs. Image layers are pushed directly to an OCI registry. Docker is required for Dockerfile `RUN` steps.

## Build and run

Build with stable Rust on Linux:

```sh
cargo build --locked --release
./target/release/imgbuild --help
```

For a quick test, start a disposable registry and build an image for the Docker daemon's architecture:

```sh
docker run --rm -d --name imgbuild-registry -p 127.0.0.1:5000:5000 registry:3
./target/release/imgbuild build --dockerfile Dockerfile --context . \
  --platforms "linux/$(docker version --format '{{.Server.Arch}}')" \
  --dest localhost:5000/example/image:test
docker stop imgbuild-registry
```

To skip unpacking a Git archive, pipe `git archive --format=tar HEAD` into the build with `--context -` and a Dockerfile path relative to the archive root. The builder keeps the uncompressed context in memory and applies a `022` umask to regular files and directories. Use a directory for large contexts or generated files that aren't in the archive.

Use a separate `--work` directory per concurrent invocation. Only build Dockerfiles you trust.

## Pipelined uploads

For concurrent builds in different repositories on one registry, set `IMGBUILD_SHARED_COPY` to an exact context source operand (including any trailing `/.`), plus `IMGBUILD_COORDINATOR_URL`, `IMGBUILD_COORDINATOR_TOKEN` and `IMGBUILD_COORDINATOR_WORKER`. The trusted job endpoint receives bearer-authenticated JSON POSTs with `worker`, `digest` and `action`. For `claim`, reply 204 to elect the uploader or 200 with `{"from":"project/repository"}` once uploaded. The uploader posts `ready` or `failed`. Scope claims to a build group and registry, expire abandoned claims and derive the source repository from the authenticated job. Only final context layers from 256 KiB to under 64 MiB with no upload in progress participate, after ordinary reuse checks. A timeout, unsupported response or failed mount falls back to the normal upload.

Set `IMGBUILD_PIPELINE_UPLOAD=1` for Dockerfile builds with large, frequently changing final-stage layers. As a new COPY or RUN layer is compressed, imgbuild sends whole multiples of 64 MiB to the registry as they become ready, at most two layers at once. A finished layer goes in one streamed request. The registry commits the blob only after compression finishes and the usual existence and mount checks miss. A failed transfer retries from the completed file. With no node cache, the first upload goes to the cache repository.

Set `IMGBUILD_PIPELINE_UPLOAD=stream` to send one open-ended PATCH as soon as the compressor starts producing output. The uploader reads the growing layer file and commits it with an empty PUT naming the final digest. The registry must accept PATCH without a content length. Coordinated shared copies and layers buffered entirely by the encoder use the normal completed-file path.

Experimental `IMGBUILD_PIPELINE_UPLOAD=prefix` requires a registry with prefix checks and live binding. The builder asks whether the first 64 KiB of compressed output rules out a repository hit. Only an explicit negative match during compression starts a growing PATCH. Otherwise the builder waits for the full digest as usual. Once known, the builder sends the digest and size separately so a waiting pull can read the upload before commit. Prefixes never identify blobs. Concurrent publications and cross-repository mounts can still make an early transfer redundant.

Small layers and local cache hits use the normal path. A local miss can send bytes for a blob already in the registry before its digest is known. Leave this off for workloads dominated by those rebuilds.

## Live staging pulls

A pull that starts before a push ends cannot get anything: a registry refuses a manifest whose layers are missing. With
`IMGBUILD_STREAM_URL` set to a staging registry that implements `/_stream/` (comma separated; a name that resolves to
several addresses is one target per address, since every replica that serves pulls keeps its own copies), the final
image's push also

- announces its manifest as soon as every layer digest is known, before any layer is uploaded
  (`PUT /_stream/manifest/<repo>/<tag or digest>`), and
- copies each layer it uploads (`PUT /_stream/blob/<repo>/<digest>`), so the registry serves the layer to a pull while
  the builder is still uploading it.

With `IMGBUILD_EARLY_RUN=1`, completed final-stage `RUN` and `COPY` layers can upload in the background while subsequent steps run (up to two early uploads per build). A normal pull can start only once the final manifest is known, but it can overlap any uploads still in progress.

With `IMGBUILD_IMAGE_VOLUME=1` as well, the builder announces an ordered series of staging-only OCI prefixes at `<tag>-ocean-warm-<arch>-1`, `-2`, and so on. A prefix includes the base or cached layers already resolved and every newly completed layer group in its actual final order, including groups from stages the final image inherits. Kubernetes can request the prefixes in order as image volumes and reuse their layers when pulling the app image. These tags are never published to Harbor; the app tag and digest are unchanged. The staging proxy falls back to the completed platform image for unused slots.

`IMGBUILD_STANDALONE_WARMUP_SLOTS=4,6` makes only those selected slots contain their newly completed layers instead of the full prefix. Use these references for independent warmup pods, not for the app. A cumulative prefix can reuse the app's unpacked filesystem; a standalone slot can start fetching without waiting for the prior prefix to unpack. Containerd must retain compressed layers (`discard_unpacked_layers = false`) for the app to reuse a standalone slot's downloaded blobs.

The destination registry stays the source of truth. Live copy failures are logged and don't fail a build. Live writes use the push credentials.

If `IMGBUILD_STREAM_URL` points at the destination registry itself, set `IMGBUILD_STREAM_LAYERS=0`. Manifests are still announced early, and each layer is uploaded once, in a request that names its digest up front. The registry must pass that upload on to waiting pulls as it arrives. This waits for compression to finish, even with `IMGBUILD_PIPELINE_UPLOAD=1`, because the digest isn't known sooner. With `IMGBUILD_PIPELINE_UPLOAD=stream`, the builder can start sending sooner instead, but pulls of those layers wait for the registry to commit them.

With `IMGBUILD_STREAM_URL`, `IMGBUILD_STREAM_LAYERS=0` and a node cache, set `IMGBUILD_DIRECT_LAYERS=1` to offer every layer file being uploaded to the destination repository, regardless of size or whether it came from the build, cache or a base image. The builder hard-links each sealed file at `$IMGBUILD_CACHE_DIR/direct/<repo-hash>-<blob-hash>`. Both hashes are lowercase SHA-256 hex without `sha256:`. Hash the UTF-8 repository name (e.g. `team/app`, without host or tag) and use the compressed blob digest for the second hash.

For a single-platform build with `IMGBUILD_EARLY_RUN=1` and `IMGBUILD_IMAGE_VOLUME=1`, direct mode also offers new final-stage layers during compression at `$IMGBUILD_CACHE_DIR/direct/<repo-hash>-growing-<warm-tag-hash>`. Hash the full next warm tag (e.g. `test-ocean-warm-amd64-2`) the same way, for slots 1–32. This works alongside `IMGBUILD_PIPELINE_UPLOAD=stream` and does not require an early registry upload. After compression the digest link is available during a pending upload or retry.

For a single-platform build whose reader uses the final platform manifest instead of warm manifests, set `IMGBUILD_DIRECT_LAYERS=child` instead of `1`. This keeps the same file links, slot numbering and early uploads, but skips the warm manifest announcements. It embeds configs up to 16 KiB in the OCI config descriptor’s `data` field so compatible clients can skip a separate fetch. The config blob is still published. Larger configs use the normal lookup. Do not select `child` if any reader waits for a warm tag.

`IMGBUILD_DIRECT_LAYERS=coordinated` opts a single-platform child build into earlier delivery. It exclusively reserves up to two upcoming growing files so a reader can connect before a short COPY or RUN, then flushes the first 4 KiB tar batch. The most recently sealed slot remains readable until the next coordinated layer seals or stage building ends, whichever comes first. This lets a late reader start from byte zero without a second file copy. Slots skipped by cache hits or left over at the end of the build are unlinked. A fresh layer served this way carries its one-based warm slot as a string in the OCI layer descriptor annotation `imgbuild.slot`. Cached layers have no slot; a split COPY offers only its first layer. Never infer the slot from the descriptor index. The annotation is a scheduling hint, not proof of content: verify the digest and size in the authenticated final manifest. The flush and annotations can change image digests. A busy slot skips the optimization without replacing another writer.

Mount only `direct/` read-only in a trusted file server on the builder. Keep the open descriptor after unlink. For a growing file, read through temporary EOFs while the link points to the same inode. After unlink, drain the descriptor again. Neither unlink nor release of the writer’s lock proves success: cancellation does both. Verify the size and digest against the authenticated warm manifest (or the final platform manifest in `child` mode) before committing the bytes. Multiple layers can share a slot; fetch any missing layers normally. Links are best-effort: a collision or filesystem error leaves the normal upload unchanged. Already-published or mounted blobs need no upload. Cache cleanup removes abandoned links older than an hour.

## Cache scope

With a persistent `IMGBUILD_CACHE_DIR`, set `IMGBUILD_LAZY_SEEDS=1` to defer importing a whole intermediate RUN's output into Docker until a later incremental build needs it. This saves work when the inputs rarely change, but the first incremental update may take longer. Final-stage and incremental RUNs still retain Docker snapshots. A missing snapshot falls back to a full RUN.

On a shared builder, set `IMGBUILD_CACHE_SCOPE` in the trusted job launcher before `imgbuild build` to keep Dockerfile cache mounts, step results and incremental seeds distinct. Include the trust domain, toolchain and build target in the scope, and keep it stable across builds that should reuse cache. Do not take it from Dockerfile arguments or other job-controlled input. Unset preserves existing cache names and keys. This does not isolate daemon or registry access; jobs must not have access to either control plane.

Set `IMGBUILD_READONLY_CACHES` in the same launcher to a space-separated list of cache mount ids that this build may read but not write. Trusted builds can then fill a cache that untrusted builds reuse without being able to change what a trusted build reads from it.

## Releases

Release Please opens a version and changelog PR from Conventional Commits on
`main`. Merging that PR creates the GitHub release and publishes a versioned
image to GHCR for Linux amd64 and arm64. Pushing a matching version tag on
`main` also publishes the image. After the first publish, set the GHCR package
visibility to **Public** to allow anonymous pulls.

```sh
docker run --rm ghcr.io/wikibusiness/docker-builder:v0.1.0 --help
```

Dockerfile `RUN` steps need access to a local Linux Docker daemon and its
storage. The container image does not start a Docker daemon.
