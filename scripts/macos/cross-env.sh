#!/usr/bin/env bash
# . scripts/macos/cross-env.sh <SDK dir>: cargo and clang settings to build for
# aarch64-apple-darwin and x86_64-apple-darwin on Linux. Needs clang, llvm-ar and rustup; the
# linker is the lld that comes with Rust, as new as the LLVM that rustc's LTO objects need.
# Oldest macOS: 10.13 on Intel (Tauri's default), 11.0 on Apple silicon (the first there is).
export SDKROOT=$1
[ -d "$SDKROOT/System/Library/Frameworks" ] || { echo "no macOS SDK at '$SDKROOT'" >&2; exit 1; }
lld=$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin/gcc-ld/ld64.lld
[ -x "$lld" ] || { echo "no linker at $lld" >&2; exit 1; }
llvm=$(dirname "$(readlink -f "$(command -v clang)")")
tools=$(mktemp -d)
for t in aarch64 x86_64; do
	a=$t min=10.13
	if [ "$t" = aarch64 ]; then a=arm64 min=11.0; fi
	target="--target=$a-apple-macosx$min -isysroot $SDKROOT"
	# Without -mlinker-version clang passes options that lld does not know.
	link="--ld-path=$lld -mlinker-version=1000"
	export "CC_${t}_apple_darwin=clang" "CXX_${t}_apple_darwin=clang++"
	export "AR_${t}_apple_darwin=$llvm/llvm-ar" "RANLIB_${t}_apple_darwin=$llvm/llvm-ranlib"
	for v in CFLAGS CXXFLAGS OBJCFLAGS; do
		export "${v}_${t}_apple_darwin=$target"
	done
	# SDL3's CMake: C and Objective-C, with test programs that it links.
	cat > "$tools/$t.cmake" <<-CMAKE
		set(CMAKE_SYSTEM_NAME Darwin)
		set(CMAKE_SYSTEM_PROCESSOR $a)
		set(CMAKE_OSX_SYSROOT "$SDKROOT")
		set(CMAKE_OSX_DEPLOYMENT_TARGET $min)
		set(CMAKE_AR "$llvm/llvm-ar" CACHE FILEPATH "")
		set(CMAKE_RANLIB "$llvm/llvm-ranlib" CACHE FILEPATH "")
		set(CMAKE_INSTALL_NAME_TOOL "$llvm/llvm-install-name-tool" CACHE FILEPATH "")
		foreach(l C CXX OBJC OBJCXX)
			set(CMAKE_\${l}_COMPILER_TARGET $a-apple-macosx$min)
		endforeach()
		foreach(l C CXX OBJC OBJCXX ASM)
			set(CMAKE_\${l}_COMPILER "$llvm/clang")
		endforeach()
		set(CMAKE_CXX_COMPILER "$llvm/clang++")
		set(CMAKE_OBJCXX_COMPILER "$llvm/clang++")
		set(CMAKE_EXE_LINKER_FLAGS_INIT "$link")
		# Pulsar links SDL3 statically. Its build makes the shared library too, which would need
		# clang's runtime library for macOS: that one may miss symbols.
		set(CMAKE_SHARED_LINKER_FLAGS_INIT "$link -Wl,-undefined,dynamic_lookup")
		set(CMAKE_FIND_ROOT_PATH "$SDKROOT")
		set(CMAKE_FIND_ROOT_PATH_MODE_PROGRAM NEVER)
		set(CMAKE_FIND_ROOT_PATH_MODE_LIBRARY ONLY)
		set(CMAKE_FIND_ROOT_PATH_MODE_INCLUDE ONLY)
	CMAKE
	export "CMAKE_TOOLCHAIN_FILE_${t}_apple_darwin=$tools/$t.cmake"
	flags=
	for f in $target $link; do flags+=" -Clink-arg=$f"; done
	export "CARGO_TARGET_${t^^}_APPLE_DARWIN_LINKER=clang" "CARGO_TARGET_${t^^}_APPLE_DARWIN_RUSTFLAGS=$flags"
done
unset lld llvm tools t a min target link flags f v
