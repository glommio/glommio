#!/usr/bin/env bash
set -euo pipefail

target="${1:-}"

sudo -E \
    PATH="${PATH}:/usr/share/rust/.cargo/bin" \
    RUSTUP_HOME="${RUSTUP_HOME:-${HOME}/.rustup}" \
    CARGO_HOME="${CARGO_HOME:-${HOME}/.cargo}" \
    TEST_TARGET="${target}" \
    bash -c '
        set -euo pipefail

        ulimit -Sl 512
        ulimit -Hl 512

        echo "PATH=${PATH}"
        rustup show

        args=(
            nextest
            run
            --locked
            --profile
            ci
        )

        if [[ -n "${TEST_TARGET}" ]]; then
            args+=(--target "${TEST_TARGET}")
        fi

        echo cargo "${args[@]}"
        nextest_status=0
        cargo "${args[@]}" || nextest_status=$?

        # Exercise `#[cfg(feature = "bytes")]` integration and unit tests that
        # are skipped under the default feature set above.
        echo cargo "${args[@]}" -p glommio --features bytes --test stream_datapath
        bytes_status=0
        cargo "${args[@]}" -p glommio --features bytes --test stream_datapath || bytes_status=$?
        echo cargo "${args[@]}" -p glommio --features bytes --lib -E '\''test(/bytes|read_buf|maybe_uninit_rx_buf|read_uninit_and_read_vec_unix/)'\''
        cargo "${args[@]}" -p glommio --features bytes --lib -E '\''test(/bytes|read_buf|maybe_uninit_rx_buf|read_uninit_and_read_vec_unix/)'\'' || bytes_status=$?

        # The filesystem operations go to io_uring wherever the kernel has
        # them, which is every runner, so their blocking-pool fallback runs
        # only when forced. The same tests, forced.
        fallback_ops=RENAMEAT,UNLINKAT,MKDIRAT,FTRUNCATE
        echo GLOMMIO_DISABLE_URING_OPS="${fallback_ops}" cargo "${args[@]}" -p glommio --test filesystem_ops
        fallback_status=0
        GLOMMIO_DISABLE_URING_OPS="${fallback_ops}" \
            cargo "${args[@]}" -p glommio --test filesystem_ops || fallback_status=$?

        # nextest cannot run doc tests, so they need a separate cargo test
        # invocation or they do not run at all. Only on the host target: a
        # doc test is documentation, which does not vary by target, and
        # running them cross-compiled needs a runner we do not have.
        doc_status=0
        if [[ -z "${TEST_TARGET}" ]]; then
            echo cargo test --doc --features glommio/bytes --locked
            cargo test --doc --features glommio/bytes --locked || doc_status=$?
        else
            echo "skipping doc tests: they run on the host target only"
        fi

        # Report all verdicts rather than stopping at the first failure, so
        # one flaky unit test cannot hide another regression.
        echo "nextest exited ${nextest_status}, bytes tests exited ${bytes_status}, the forced fallback ${fallback_status}, doc tests exited ${doc_status}"
        if [[ "${nextest_status}" -ne 0 || "${bytes_status}" -ne 0 || "${fallback_status}" -ne 0 || "${doc_status}" -ne 0 ]]; then
            exit 1
        fi
    '
