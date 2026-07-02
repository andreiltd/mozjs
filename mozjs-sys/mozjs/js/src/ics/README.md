# IC corpus

This directory is available to include a pre-collected IC corpus which will be
used if `--enable-aot-ics` is configured.

## (Re-)collecting a corpus

The corpus is not checked into upstream because it would change too frequently.
The test harnesses used to collect the corpus are not part of this trimmed
mozjs source tree; use a full Firefox/SpiderMonkey checkout as a scaffold and
test harness provider when rebuilding it. The source under test must still be
the current mozjs checkout. Prefer a scaffold checkout that matches the
SpiderMonkey revision being packaged; a newer checkout may contain tests for
features this mozjs snapshot does not have.

Use the repo-owned helper:

```shell
python3 mozjs-sys/etc/rebuild-ic-corpus.py \
  --scaffold-root ~/workspace/firefox \
  --jobs "$(nproc)"
```

The helper overlays the current `mozjs-sys/mozjs` sources into a scratch copy of
the scaffold, builds a PBL shell for corpus collection, runs jit-tests and
jstests, installs the generated `IC-*` files into this directory, then builds a
second AOT shell and re-runs the same tests for validation.

The manual flow is:

1. Build a PBL-only native SpiderMonkey shell with the following configuration:

```plain
# file mozconfig.pbl.native.release.ics
ac_add_options --enable-project=js
ac_add_options --enable-application=js
ac_add_options --enable-optimize=-O3
ac_add_options --enable-portable-baseline-interp
ac_add_options --enable-portable-baseline-interp-force
ac_add_options --enable-aot-ics
ac_add_options --enable-aot-ics-force
ac_add_options --enable-aot-ics-enforce
ac_add_options --prefix=obj-release/dist
mk_add_options MOZ_OBJDIR=obj-release-ics
```

```shell
MOZCONFIG=mozconfig.pbl.native.release.ics ./mach build
```

2. Run both the jit-tests and jstests with this shell, collecting IC files:

```shell
AOT_ICS_KEEP_GOING=1 js/src/jit-test/jit_test.py obj-release-ics/dist/bin/js
AOT_ICS_KEEP_GOING=1 js/src/tests/jstests.py obj-release-ics/dist/bin/js
```

3. Remove the existing corpus and move these files into the directory (use
   `find` to avoid "command line too long" errors):

```shell
find js/src/ics/ -name 'IC-*' -exec rm {} \;
find . -maxdepth 1 -name 'IC-*' -exec mv {} js/src/ics/ \;
```

4. Remove duplicates and remove ICs that depend on platform-dependent CacheIR
   opcodes (e.g. those that are disabled on 32-bit targets):

```shell
cd js/src/ics/
./remove-duplicates.py
./remove-platform-dependent-ics.py
```

5. Build a new PBL-based SpiderMonkey with AOT ICs:

```plain
# file mozconfig.pbl.native.release
ac_add_options --enable-project=js
ac_add_options --enable-application=js
ac_add_options --enable-optimize=-O3
ac_add_options --enable-portable-baseline-interp
ac_add_options --enable-portable-baseline-interp-force
ac_add_options --enable-aot-ics
ac_add_options --prefix=obj-release/dist
mk_add_options MOZ_OBJDIR=obj-release
```
