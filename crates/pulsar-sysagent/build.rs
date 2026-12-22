fn main() {
	// Windows: must start on a PC without the Visual C++ runtime (no VCRUNTIME140.dll import).
	static_vcruntime::metabuild();
	println!("cargo:rerun-if-changed=build.rs");
}
