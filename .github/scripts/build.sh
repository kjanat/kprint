#!/usr/bin/env bash
set -euo pipefail

: "${TARGET:?}" "${BUILD:?}" "${PROFILE:?}"

case "${PROFILE}" in
	debug) release='' ;;
	release) release=1 ;;
	*)
		echo "unknown profile ${PROFILE}" >&2
		exit 1
		;;
esac

# Preview and nightly jobs override the manifest version in their checkout.
lock_flag=--locked
if [[ -n "${BUILD_VERSION:-}" ]]; then
	lock_flag=''
fi

# cargo-zigbuild takes the glibc version to link against as a suffix of the target.
cargo_target="${TARGET}"
cargo=cargo
if [[ "${BUILD}" == zigbuild ]]; then
	cargo_target="${TARGET}.${GLIBC:?}"
	cargo='cargo-zigbuild'
	if [[ "${TARGET}" == aarch64-unknown-linux-gnu ]]; then
		script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
		export CARGO_ZIGBUILD_ZIG_PATH="${script_dir}/zig-aarch64.sh"
	fi
fi

setup() {
	case "${BUILD}" in
		cargo)
			rustup target add "${TARGET}"
			if [[ "${TARGET}" == *-musl ]]; then
				sudo apt-get update
				if ! apt-cache show musl-tools >/dev/null 2>&1; then
					# Some hosted Ubuntu images lack the distro's APT sources.
					. /etc/os-release
					[[ "${ID}" == ubuntu ]] || return 1
					local mirror=https://archive.ubuntu.com/ubuntu
					if [[ "$(dpkg --print-architecture)" == arm64 ]]; then
						mirror=https://ports.ubuntu.com/ubuntu-ports
					fi
					printf 'Types: deb\nURIs: %s\nSuites: %s %s-updates %s-security\nComponents: main universe\nSigned-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg\n' \
						"${mirror}" "${VERSION_CODENAME}" "${VERSION_CODENAME}" "${VERSION_CODENAME}" \
						| sudo tee /etc/apt/sources.list.d/kprint-ubuntu.sources >/dev/null
					sudo apt-get update
				fi
				sudo apt-get install --yes musl musl-dev musl-tools
			fi
			;;
		zigbuild)
			rustup target add "${TARGET}"
			cargo install cargo-zigbuild --locked --version 0.23.0
			;;
		cross)
			cargo install cross --locked --git https://github.com/cross-rs/cross --rev 36c0d7810ddde073f603c82d896c2a6c886ff7a4
			;;
		musl-image) ;;
		*)
			echo "unknown build ${BUILD}" >&2
			exit 1
			;;
	esac
}

build() {
	case "${BUILD}" in
		cargo) cargo build -p kprint ${lock_flag:+"$lock_flag"} --target "${TARGET}" ${release:+--release} ;;
		zigbuild) cargo zigbuild -p kprint ${lock_flag:+"$lock_flag"} --target "${cargo_target}" ${release:+--release} ;;
		cross) cross build -p kprint ${lock_flag:+"$lock_flag"} --target "${TARGET}" ${release:+--release} ;;
		musl-image)
			docker run --rm --volume "${PWD}:/home/rust/src" --workdir /home/rust/src "${IMAGE:?}" \
				bash -c "rustup target add ${TARGET} && cargo build -p kprint ${lock_flag} --target ${TARGET} ${release:+--release}"
			sudo chown -R "$(id -u):$(id -g)" target
			;;
		*)
			echo "unknown build ${BUILD}" >&2
			exit 1
			;;
	esac
}

check_glibc() {
	local binary="target/${TARGET}/${PROFILE}/kprint" required
	required="$(objdump -T "${binary}" | grep -oE 'GLIBC_[0-9]+\.[0-9]+' | sed 's/GLIBC_//' | sort -uV | tail -1)"
	echo "${binary} requires glibc ${required} (max allowed: ${GLIBC:?})"
	[[ "$(printf '%s\n%s\n' "${required}" "${GLIBC}" | sort -V | tail -1)" == "${GLIBC}" ]]
}

run_tests() {
	"${cargo}" build -p test-process-plugin ${lock_flag:+"$lock_flag"} --target "${cargo_target}" ${release:+--release}
	"${cargo}" test ${lock_flag:+"$lock_flag"} --target "${cargo_target}" --all-features ${release:+--release}
}

package() {
	cd "target/${TARGET}/${PROFILE}"
	if [[ "${RUNNER_OS:-}" == Windows ]]; then
		7z a -mx9 "kprint-${TARGET}.zip" kprint.exe
	else
		zip "kprint-${TARGET}.zip" kprint
	fi
}

case "${1:-}" in
	setup) setup ;;
	build) build ;;
	check-glibc) check_glibc ;;
	test) run_tests ;;
	package) package ;;
	*)
		echo "usage: $0 setup|build|check-glibc|test|package" >&2
		exit 2
		;;
esac
