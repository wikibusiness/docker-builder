# Changelog

## [0.2.0](https://github.com/wikibusiness/docker-builder/compare/v0.1.0...v0.2.0) (2027-01-01)


### Features

* add IMGBUILD_CACHE_SCOPE to separate build caches ([#5](https://github.com/wikibusiness/docker-builder/issues/5)) ([6a78080](https://github.com/wikibusiness/docker-builder/commit/6a780808f6fd5ce9e45a1ad8a0ff9cac72ebb6d0))
* add opt-in per-layer timing events (IMGBUILD_LAYER_TIMING) ([33467ce](https://github.com/wikibusiness/docker-builder/commit/33467ceb63a9c8d1d03b73066b360ba4383ed8d6))
* allow selected warmup slots to fetch independently ([d6187ef](https://github.com/wikibusiness/docker-builder/commit/d6187efaf2052a04852f267d963b67847f6f284e))
* announce a staging-only image prefix for Kubernetes image volumes ([3456ded](https://github.com/wikibusiness/docker-builder/commit/3456dedb1a5209bdb8fa9655b0231527202425d7))
* announce ordered staging-only image prefixes for each completed layer group ([69fdc8e](https://github.com/wikibusiness/docker-builder/commit/69fdc8e34287d95b9de77f63359d366de3ae8c66))
* announce ordered staging-only image prefixes for Kubernetes image volumes ([8e7c03c](https://github.com/wikibusiness/docker-builder/commit/8e7c03cea7e6f7294aec8face8c963835e420a29))
* copy the pushed image to staging registries while it uploads ([#6](https://github.com/wikibusiness/docker-builder/issues/6)) ([02a8f0f](https://github.com/wikibusiness/docker-builder/commit/02a8f0f175afe5d6cf70818987d54c94c7303d77))
* emit opt-in per-layer timing events with IMGBUILD_LAYER_TIMING ([72e5dca](https://github.com/wikibusiness/docker-builder/commit/72e5dcadcad3f90471aecece73d5e7f37144cb4a))
* export Dockerfile stages before the final image is ready ([00828a9](https://github.com/wikibusiness/docker-builder/commit/00828a94948a3a35bd28f72faa779d5eb8454eb4))
* let selected warmup slots fetch independently ([624d2ed](https://github.com/wikibusiness/docker-builder/commit/624d2ed321aa0c6c77c823149abfd39364b95306))
* mount chosen caches read-only ([#21](https://github.com/wikibusiness/docker-builder/issues/21)) ([aeef8ba](https://github.com/wikibusiness/docker-builder/commit/aeef8badd84f8a316d13b2e178491fcc9258832c))
* stream each layer to waiting pulls from its only upload ([#26](https://github.com/wikibusiness/docker-builder/issues/26)) ([7fb82de](https://github.com/wikibusiness/docker-builder/commit/7fb82de1f8eb9b8958a8d569c238d8c8b7ff038e))
* stream layers to the registry while they are being built ([#28](https://github.com/wikibusiness/docker-builder/issues/28)) ([227619d](https://github.com/wikibusiness/docker-builder/commit/227619d01e46dbb72e2c344d3040123fc9432832))
* upload each layer once when streaming to the destination registry ([#25](https://github.com/wikibusiness/docker-builder/issues/25)) ([2f517c2](https://github.com/wikibusiness/docker-builder/commit/2f517c272ce5d3b01ca9f3dbb63d9a871f9842bf))


### Bug Fixes

* copy containerd blobs into the node cache atomically ([#18](https://github.com/wikibusiness/docker-builder/issues/18)) ([47f4c05](https://github.com/wikibusiness/docker-builder/commit/47f4c053c7fee884d8ffa7a40bc31e2e2f9a3e7a))
* deduplicate repeated build platforms ([ec2f2c4](https://github.com/wikibusiness/docker-builder/commit/ec2f2c453a21d3c9768d17fe4833e35086ef8456))
* don't let an image fill a read-only cache ([#22](https://github.com/wikibusiness/docker-builder/issues/22)) ([2e1f59c](https://github.com/wikibusiness/docker-builder/commit/2e1f59c0246fb43f16bcd374dac4cc07ef6bdda0))
* export build files directly to the requested directory ([93c5d8e](https://github.com/wikibusiness/docker-builder/commit/93c5d8e86a543b5353c14f3dfc50a66ad672dfe7))
* export build files directly to the requested directory ([6af090b](https://github.com/wikibusiness/docker-builder/commit/6af090b384001106fcf5dc363d0284fb81cb7343))
* never rewrite a kept layer subset that other builds are reading ([#17](https://github.com/wikibusiness/docker-builder/issues/17)) ([e820054](https://github.com/wikibusiness/docker-builder/commit/e8200540afd7a3b7beb99b1d4c5ac42731c5035c))
* preserve same-size output rewrites in incremental RUN seeds ([#19](https://github.com/wikibusiness/docker-builder/issues/19)) ([f0ed2ee](https://github.com/wikibusiness/docker-builder/commit/f0ed2eeba30501a199000304c9fd81ba3d5a490d))
* repair same-size CDN asset mismatches before release ([02d9fe9](https://github.com/wikibusiness/docker-builder/commit/02d9fe9219cd088b5417e0a49d50fd21319d9d73))
* retry transient registry errors when pushing ([#23](https://github.com/wikibusiness/docker-builder/issues/23)) ([1e950ee](https://github.com/wikibusiness/docker-builder/commit/1e950eece6dc6b26331e47b85ae9afce88ab984b))
* verify streamed CDN assets during final sync ([49b9c3e](https://github.com/wikibusiness/docker-builder/commit/49b9c3ef91c2db472dd1c1efaf9ba264dc89e412))


### Performance Improvements

* add opt-in lazy seed imports for whole RUN steps ([f334f96](https://github.com/wikibusiness/docker-builder/commit/f334f96e62ed1192fd85d16f4d36e05b048f3c6f))
* add opt-in lazy seed imports to skip Docker imports on cold builds ([b165275](https://github.com/wikibusiness/docker-builder/commit/b16527599ad7c3afda0fb65146fb84f395de7166))
* add opt-in prefix-checked early layer upload ([#29](https://github.com/wikibusiness/docker-builder/issues/29)) ([7ea82f6](https://github.com/wikibusiness/docker-builder/commit/7ea82f6bda0bc450b8a8372f04cde23866eed111))
* coordinate early layer pulls for single-platform child builds ([#31](https://github.com/wikibusiness/docker-builder/issues/31)) ([2705d82](https://github.com/wikibusiness/docker-builder/commit/2705d82b5101899bfcabd8439f8ec2389dcef082))
* keep the last sealed coordinated slot readable for late readers ([#32](https://github.com/wikibusiness/docker-builder/issues/32)) ([9f2fefa](https://github.com/wikibusiness/docker-builder/commit/9f2fefa2ef282cb0755a3ea3c75ba7e7d8f72f20))
* let a local file server stream layers while they are being built ([#30](https://github.com/wikibusiness/docker-builder/issues/30)) ([d23bdb0](https://github.com/wikibusiness/docker-builder/commit/d23bdb0c03dfd4b447fcb16ddac4307443ea613b))
* let concurrent builds share one upload of a common COPY layer ([c2724b4](https://github.com/wikibusiness/docker-builder/commit/c2724b49c09625517bc9cfe6cd7bef7fff1698cd))
* overlap layer compression with registry upload (opt-in) ([c1ec4d9](https://github.com/wikibusiness/docker-builder/commit/c1ec4d93e0769d7a874c9938ec6b6d901d8afb4b))
* overlap layer compression with registry upload behind IMGBUILD_PIPELINE_UPLOAD ([9eab802](https://github.com/wikibusiness/docker-builder/commit/9eab8024bbbb67c089aa2e49d0691dde87aba939))
* send Docker only the layers it lacks ([#20](https://github.com/wikibusiness/docker-builder/issues/20)) ([1527b83](https://github.com/wikibusiness/docker-builder/commit/1527b8389fad67be3d429ca4c266ad781f2be568))
* simplify the builder and add opt-in git archive build context ([89cffec](https://github.com/wikibusiness/docker-builder/commit/89cffec70af1feab25dd03cc6267417b3071df30))
* simplify the image builder and accept a git archive as build context ([8613599](https://github.com/wikibusiness/docker-builder/commit/861359917167e8b07991f71e20a52f9fbdc627f4))
* stream layer uploads instead of pausing every 64 MiB ([#24](https://github.com/wikibusiness/docker-builder/issues/24)) ([bd7eac4](https://github.com/wikibusiness/docker-builder/commit/bd7eac42650c6fffe95b76e43139df40330c0c03))

## 0.1.0 (2026-11-19)


### Features

* publish versioned multi-platform Docker images with Release Please ([7b8ecd3](https://github.com/wikibusiness/docker-builder/commit/7b8ecd3a439e6ab20b5a184929339cbf3966c93f))
