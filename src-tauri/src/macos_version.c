// `@available` in SDL3's Objective-C calls this function. It is in clang's runtime library, which
// rustc does not link (`-nodefaultlibs`) and clang on Linux does not have for macOS. Rust's std
// has one too, but fat LTO (`[profile.release]`) drops it: only C code calls it. Hence weak.
#include <stdint.h>
#include <stdlib.h>
#include <sys/sysctl.h>

__attribute__((weak, visibility("hidden"))) int32_t
__isPlatformVersionAtLeast(uint32_t platform, uint32_t major, uint32_t minor, uint32_t patch)
{
	(void)platform; // always macOS here
	static _Atomic uint32_t known;
	uint32_t now = known;
	if (!now) {
		// From 10.13.4 on. Older ones count as 10.13, the oldest that Pulsar runs on.
		char text[32] = "";
		size_t size = sizeof text - 1;
		unsigned long part[3] = { 10, 13, 0 };
		if (sysctlbyname("kern.osproductversion", text, &size, NULL, 0) == 0 && text[0]) {
			char *at = text;
			for (int i = 0; i < 3; i++) {
				part[i] = strtoul(at, &at, 10);
				if (*at == '.')
					at++;
			}
		}
		now = (uint32_t)(part[0] << 16 | (part[1] & 255) << 8 | (part[2] & 255));
		known = now;
	}
	return now >= (major << 16 | (minor & 255) << 8 | (patch & 255));
}
