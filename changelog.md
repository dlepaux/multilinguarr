# [1.6.0](https://github.com/dlepaux/multilinguarr/compare/v1.5.0...v1.6.0) (2026-12-20)


### Features

* **routes:** a library route can keep its titles out of the other-language instances (MED-114) ([173e7db](https://github.com/dlepaux/multilinguarr/commit/173e7db1b61360d8931eff0f3a0d6f90173d1786))

# [1.5.0](https://github.com/dlepaux/multilinguarr/compare/v1.4.4...v1.5.0) (2026-12-19)


### Bug Fixes

* **link:** keep a link that vanished mid-prune and declare the hardlink limit, as the re-review asked (MED-111) ([0b67d16](https://github.com/dlepaux/multilinguarr/commit/0b67d16e4fe30b345a6a44bd4b1b74a27d69637f))
* **link:** prune only a title's own links at the other roots, so instances whose tags disagree never delete each other's links (MED-111) ([e575f6b](https://github.com/dlepaux/multilinguarr/commit/e575f6b445d6ef0803c2cb6cdf82f10b83cb2a13))


### Features

* **config:** tag-routed library roots per instance, so a tagged title can live in its own library (MED-111) ([087d2bc](https://github.com/dlepaux/multilinguarr/commit/087d2bceddb74ab951f585ef3e317b6b73d07119))
* **link:** route each title to the library its arr tags name, so a kids title lives in a kids library (MED-111) ([ca08660](https://github.com/dlepaux/multilinguarr/commit/ca08660ad9854fb1fd5f900cd3efce11aad25da4))

## [1.4.4](https://github.com/dlepaux/multilinguarr/compare/v1.4.3...v1.4.4) (2026-12-07)


### Bug Fixes

* **docker:** upgrade the runtime's Alpine packages at build ([846c6d0](https://github.com/dlepaux/multilinguarr/commit/846c6d038c790f2fbea775e1f870ac8a26ab75bc))

## [1.4.3](https://github.com/dlepaux/multilinguarr/compare/v1.4.2...v1.4.3) (2026-11-27)


### Bug Fixes

* **cross-instance:** retry-safe season sync, and leave a tombstoned series alone (MED-83) ([2649735](https://github.com/dlepaux/multilinguarr/commit/2649735f1f1b302914bbd57d955d9e41d73a4961))

## [1.4.2](https://github.com/dlepaux/multilinguarr/compare/v1.4.1...v1.4.2) (2026-11-27)


### Bug Fixes

* **cross-instance:** monitor and search the imported season a sibling already holding the series lacks (MED-83) ([0bc972f](https://github.com/dlepaux/multilinguarr/commit/0bc972f14c21b3e9f36dc51be6b1bb6842a1aeef))
* **reconcile:** name each file regenerate skips, and why (MED-82) ([ce6f845](https://github.com/dlepaux/multilinguarr/commit/ce6f845bd7631cbac7b8b27a6f80425469a20700))

## [1.4.1](https://github.com/dlepaux/multilinguarr/compare/v1.4.0...v1.4.1) (2026-11-23)


### Bug Fixes

* **deps:** take the SQLite and url advisory fixes, declare the two without one ([89feaba](https://github.com/dlepaux/multilinguarr/commit/89feaba6c7a956aa3375ff5ad7ee8207cd398717))
* **detection:** read ffprobe tag keys case-insensitively ([829f5e5](https://github.com/dlepaux/multilinguarr/commit/829f5e5dce4684bc21d3b775704c31a027ce4080))

# [1.4.0](https://github.com/dlepaux/multilinguarr/compare/v1.3.7...v1.4.0) (2026-10-29)


### Bug Fixes

* **delete:** a primary delete keeps a sibling's own links (MED-2) ([e909560](https://github.com/dlepaux/multilinguarr/commit/e9095603c6a1e66c038d240b83db165a5486a5bd))
* **delete:** never destroy what a sibling instance owns ([b01225b](https://github.com/dlepaux/multilinguarr/commit/b01225b8b1686664baf2775d8ab35903be2928d8))
* **detection:** read a missing HEVC header size as zero (MED-23) ([d4ea067](https://github.com/dlepaux/multilinguarr/commit/d4ea067567658fdfaf92b6aabbe97d95386ca3f5))
* **link:** keep relative fallback links on alternate deletes (MED-2) ([17a5ead](https://github.com/dlepaux/multilinguarr/commit/17a5eadb7c05ed4d54f8a7da48c5751b86676380))


### Features

* **detection:** count imports whose HEVC header lacks parameter sets (MED-23) ([8614abd](https://github.com/dlepaux/multilinguarr/commit/8614abd321ed92089be4c7e63eaee6bb9b73af2a))

## [1.3.7](https://github.com/dlepaux/multilinguarr/compare/v1.3.6...v1.3.7) (2026-10-24)


### Bug Fixes

* **deps:** bump rustls-webpki, webpki-root-certs and ctutils (RUSTSEC-2026-0382/0383/0385) ([#46](https://github.com/dlepaux/multilinguarr/issues/46)) ([5daf357](https://github.com/dlepaux/multilinguarr/commit/5daf3577891b721bd8647ba06c516a41daa2a32c))

## [1.3.6](https://github.com/dlepaux/multilinguarr/compare/v1.3.5...v1.3.6) (2026-10-15)


### Bug Fixes

* **deps:** update rust crate sqlx to 0.9 ([#27](https://github.com/dlepaux/multilinguarr/issues/27)) ([8eb5ff5](https://github.com/dlepaux/multilinguarr/commit/8eb5ff57c70d699f4acb884414332d961f823bfe))

## [1.3.5](https://github.com/dlepaux/multilinguarr/compare/v1.3.4...v1.3.5) (2026-10-15)


### Bug Fixes

* **deps:** update rust crate utoipa to v6 ([#40](https://github.com/dlepaux/multilinguarr/issues/40)) ([24bd2b1](https://github.com/dlepaux/multilinguarr/commit/24bd2b194a70623fb5550124375f953ccdb70c12))

## [1.3.4](https://github.com/dlepaux/multilinguarr/compare/v1.3.3...v1.3.4) (2026-10-14)


### Bug Fixes

* **deps:** rustls 0.23.46 for RUSTSEC-2026-0346 to 0349 ([8a0c487](https://github.com/dlepaux/multilinguarr/commit/8a0c4877d53c51d1c11feda94336bee641314d5e))

## [1.3.3](https://github.com/dlepaux/multilinguarr/compare/v1.3.2...v1.3.3) (2026-10-04)


### Bug Fixes

* **deps:** update rust crate utoipa-axum to 0.3 ([#29](https://github.com/dlepaux/multilinguarr/issues/29)) ([ebc3bfd](https://github.com/dlepaux/multilinguarr/commit/ebc3bfd910b18e139679168fa3a352bcbbaa21d5))

## [1.3.2](https://github.com/dlepaux/multilinguarr/compare/v1.3.1...v1.3.2) (2026-10-04)


### Bug Fixes

* **deps:** update rust crate tower-http to 0.7 ([#28](https://github.com/dlepaux/multilinguarr/issues/28)) ([686cf5c](https://github.com/dlepaux/multilinguarr/commit/686cf5c5749d25fdf6d632974c4871dc9f18df22))

## [1.3.1](https://github.com/dlepaux/multilinguarr/compare/v1.3.0...v1.3.1) (2026-10-04)


### Bug Fixes

* **deps:** update rust crate metrics-exporter-prometheus to 0.18 ([#26](https://github.com/dlepaux/multilinguarr/issues/26)) ([0573669](https://github.com/dlepaux/multilinguarr/commit/0573669ac373519f8f4b77836444b400ba2be417))

# [1.3.0](https://github.com/dlepaux/multilinguarr/compare/v1.2.4...v1.3.0) (2026-09-25)


### Bug Fixes

* **link:** weigh a same-named link from the other instance, and link every library ([a4ea342](https://github.com/dlepaux/multilinguarr/commit/a4ea3424d5d213309441890f23e691bc05d5e93a))
* **queue:** reprocess never replays completed jobs ([bc5496f](https://github.com/dlepaux/multilinguarr/commit/bc5496f2694dcacea1da05886793b58530876088))


### Features

* **observability:** count permanent handler failures by kind ([eafcefd](https://github.com/dlepaux/multilinguarr/commit/eafcefd232d3f88ae7969a413207a7028f12b0e7))

## [1.2.4](https://github.com/dlepaux/multilinguarr/compare/v1.2.3...v1.2.4) (2026-09-25)


### Bug Fixes

* **cross-instance:** never cross-add a title whose original language is the source's own ([756e022](https://github.com/dlepaux/multilinguarr/commit/756e0227f3985c6ad03a083eaf606db871f36bd0))

## [1.2.3](https://github.com/dlepaux/multilinguarr/compare/v1.2.2...v1.2.3) (2026-09-15)


### Bug Fixes

* **deps:** update event-listener to 5.4.2 for RUSTSEC-2026-0221 ([562e4f8](https://github.com/dlepaux/multilinguarr/commit/562e4f8ddae70e83feea4cbfc20b4bc17ed94620))
* **deps:** update rustls, h2, chacha20 and spin for open advisories ([f63d152](https://github.com/dlepaux/multilinguarr/commit/f63d1522cdfda4d3059dfb4b47c7237bb9103bfd))

## [1.2.2](https://github.com/dlepaux/multilinguarr/compare/v1.2.1...v1.2.2) (2026-07-10)


### Bug Fixes

* **reconcile:** apply the episode keep-policy in the regenerate walk ([c4d4395](https://github.com/dlepaux/multilinguarr/commit/c4d4395d3ba584b718907cec74ce464d305fd306))

## [1.2.1](https://github.com/dlepaux/multilinguarr/compare/v1.2.0...v1.2.1) (2026-07-10)


### Bug Fixes

* **link:** decide link targets by language, dedupe episodes per library ([c385413](https://github.com/dlepaux/multilinguarr/commit/c3854139d3c8d05d24d90476ad6c0092d4470f9d))
* **link:** let an instance replace its own episode link on upgrade ([e4c85fc](https://github.com/dlepaux/multilinguarr/commit/e4c85fc141d9c1be455907579b1a83b6e7ef9a27))

# [1.2.0](https://github.com/dlepaux/multilinguarr/compare/v1.1.0...v1.2.0) (2026-06-14)


### Features

* **detection:** language+role-aware has_base_audio_track ([1c54f9e](https://github.com/dlepaux/multilinguarr/commit/1c54f9ea8c669b3f481a71389868e2aa0eac0928))
* **detection:** parse audio channel count + commentary disposition ([7ab092d](https://github.com/dlepaux/multilinguarr/commit/7ab092d32e3cb0615f9c86fe826a83abd604f20c))
* **handler:** observe-only audio-truth skip counter on import ([5ba1f32](https://github.com/dlepaux/multilinguarr/commit/5ba1f32026f73ca9387360e9d2d6b5c182aa9b93))
* **reconcile:** emit audio-truth skip counter on reconcile path ([8756571](https://github.com/dlepaux/multilinguarr/commit/87565714483368c643127cdb49937560ed2779c1))

# [1.1.0](https://github.com/dlepaux/multilinguarr/compare/v1.0.0...v1.1.0) (2026-04-26)


### Features

* **client:** add ArrError::Conflict variant and classify 409 structurally ([4cb4393](https://github.com/dlepaux/multilinguarr/commit/4cb4393fa076602d56eb6227b5c2c374e18d8fd5))
* **client:** treat 409 as already-existed via AddOutcome (closes cross-instance race) ([ac0f761](https://github.com/dlepaux/multilinguarr/commit/ac0f7619612e33fdf8a05be8307e19d9513b270b))
* **handler:** emit wrong_language_skip_total counter on alternate-instance mismatches ([a503e61](https://github.com/dlepaux/multilinguarr/commit/a503e6139ee9ea73581c643b0fa861eb7a95c502))
* **handler:** instrument language-tag fallback as INFO + counter ([26c26ec](https://github.com/dlepaux/multilinguarr/commit/26c26ec39faf3fe5a4e4429f52f6ed6dfd772c64))
* **observability:** metrics design foundation — buckets, HELP, ffprobe histogram fix, DLQ gauge ([580a87f](https://github.com/dlepaux/multilinguarr/commit/580a87f799ebcc5e704fb04b2a45caa373012f8b))
* **webhook:** surface raw eventType for unknown events + emit bounded counter ([991aab2](https://github.com/dlepaux/multilinguarr/commit/991aab21118b078499b671f47186cfc0d4ad3582))

# 1.0.0 (2026-04-10)


### Features

* initial release ([1c26966](https://github.com/dlepaux/multilinguarr/commit/1c26966fd8f8dabbddd9890798e32f2cb2bef89d))

# Changelog

All notable changes to this project will be documented in this file.
