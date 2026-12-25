fn main() {
    println!("cargo:rerun-if-changed=src/native/desktop.cpp");
    println!("cargo:rerun-if-changed=src/native/surface.cpp");
    println!("cargo:rerun-if-changed=src/native/pulse.cpp");
    println!("cargo:rerun-if-changed=src/native/limiter.cpp");
    println!("cargo:rerun-if-changed=src/native/nvEncodeAPI.h");
    println!("cargo:rerun-if-changed=ui");
    #[cfg(target_os = "macos")]
    {
        println!("cargo:rerun-if-changed=src/macos/sound.m");
        cc::Build::new()
            .file("src/macos/sound.m")
            .flag("-fobjc-arc")
            .flag("-mmacosx-version-min=11.0")
            .flag("-Wno-unused-parameter")
     // Newer calls are looked up at run time.
            .flag("-Wno-unguarded-availability-new")
            .compile("quant_sound");
        println!("cargo:rustc-link-lib=framework=CoreAudio");
        println!("cargo:rustc-link-lib=framework=Foundation");
    }
    #[cfg(windows)]
    {
        let mut build = cc::Build::new();
        build
            .cpp(true)
            .file("src/native/desktop.cpp")
            .file("src/native/surface.cpp")
            .file("src/native/pulse.cpp")
            .file("src/native/limiter.cpp")
            .flag_if_supported("/utf-8")
            .flag_if_supported("/std:c++20")
            .flag_if_supported("/EHsc")
            .flag_if_supported("/bigobj");
        // C++/WinRT headers for Windows.Graphics.Capture ship with the Windows SDK.
        let kits = std::path::Path::new(r"C:\Program Files (x86)\Windows Kits\10\Include");
        let mut versions: Vec<_> = std::fs::read_dir(kits)
            .map(|d| d.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        versions.sort();
        if let Some(dir) = versions
            .into_iter()
            .rev()
            .map(|v| v.join("cppwinrt"))
            .find(|d| d.join(r"winrt\Windows.Graphics.Capture.h").exists())
        {
            build.include(dir);
        }
        build.compile("desktop");
        for lib in [
            "d3d11",
            "dxgi",
            "pdh",
            "advapi32",
            "iphlpapi",
            "ws2_32",
            "shell32",
            "uuid",
            "user32",
            "gdi32",
            "gdiplus",
            "ole32",
            "mfplat",
            "mfuuid",
            "strmiids",
            "windowsapp",
        ] {
            println!("cargo:rustc-link-lib={lib}");
        }
        winresource::WindowsResource::new()
            .set_icon("icon.ico")
            .set("ProductName", "QUANT")
            .set("FileDescription", "QUANT")
            .set("OriginalFilename", "QUANT.exe")
            .compile()
            .unwrap();
    }
}
