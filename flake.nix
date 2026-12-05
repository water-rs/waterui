{
  description = "Locked Linux native dependencies for WaterUI CI and development";

  inputs = {
    # Pin stable NixOS (glibc 2.42) rather than rolling nixos-unstable (glibc 2.43+):
    # glibc 2.43+ versions standard libm symbols (acosf/asinf/atan2f/cosh/sinh) that
    # rustup's host-glibc rustc cannot dlopen when loading proc-macro .so crates on Ubuntu 24.04.
    nixpkgs.url = "https://channels.nixos.org/nixos-26.05/nixexprs.tar.xz";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f system);
    in
    {
      packages = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
        in
        {
          runtime-fonts-conf = pkgs.makeFontsConf {
            fontDirectories = [
              pkgs.noto-fonts
              pkgs.noto-fonts-cjk-sans
            ];
          };
        }
      );

      devShells = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
          inherit (pkgs) lib;

          rpathFlags = pkgsList:
            lib.concatMapStringsSep " " (p: "-rpath ${lib.getLib p}/lib") pkgsList;

          desktopLibs = [
            pkgs.alsa-lib
            pkgs.libva
            pkgs.fontconfig
            pkgs.libgbm
            pkgs.mesa
            pkgs.libglvnd
            pkgs.libxcb
            pkgs.glib
            pkgs.pango
            pkgs.gdk-pixbuf
            pkgs.gtk4
            pkgs.pipewire
            pkgs.systemdLibs
            pkgs.wayland
            pkgs.wayland-protocols
            pkgs.libxkbcommon
          ];

          desktopRpathLibs = [
            pkgs.stdenv.cc.cc.lib
            pkgs.libgbm
            pkgs.mesa
            pkgs.libglvnd
            pkgs.wayland
            pkgs.libxkbcommon
            pkgs.libxcb
            pkgs.libva
            pkgs.alsa-lib
            pkgs.pipewire
            pkgs.systemdLibs
            pkgs.fontconfig
            pkgs.glib
            pkgs.pango
            pkgs.gdk-pixbuf
            pkgs.gtk4
          ];

          cefRuntimeLibs = [
            pkgs.glib
            pkgs.nss
            pkgs.nspr
            pkgs.atk
            pkgs.at-spi2-atk
            pkgs.at-spi2-core
            pkgs.libdrm
            pkgs.expat
            pkgs.libxkbcommon
            pkgs.libgbm
            pkgs.gtk3
            pkgs.pango
            pkgs.cairo
            pkgs.alsa-lib
            pkgs.dbus
            pkgs.cups
            pkgs.libGL
            pkgs.udev
            pkgs.systemdLibs
            pkgs.libxcb
            pkgs.libx11
            pkgs.libxcomposite
            pkgs.libxdamage
            pkgs.libxext
            pkgs.libxfixes
            pkgs.libxrandr
            pkgs.libxshmfence
          ];

          doctorLibs = [
            pkgs.gtk4
            pkgs.pango
            pkgs.wayland
            pkgs.wayland-protocols
            pkgs.alsa-lib
            pkgs.libgbm
            pkgs.mesa
            pkgs.libglvnd
            pkgs.libxcb
            pkgs.fontconfig
            pkgs.cacert
          ];

          doctorRpathLibs = [
            pkgs.libgbm
            pkgs.mesa
            pkgs.libglvnd
            pkgs.wayland
            pkgs.libxcb
            pkgs.alsa-lib
            pkgs.fontconfig
            pkgs.gtk4
          ];

          gpuLibs = [
            pkgs.vulkan-loader
            pkgs.vulkan-headers
            pkgs.mesa
          ];

          gpuRpathLibs = [
            pkgs.vulkan-loader
            pkgs.mesa
          ];

          fontsConf = self.packages.${system}.runtime-fonts-conf;
          icdArch = if pkgs.stdenv.hostPlatform.isx86_64 then "x86_64" else "aarch64";
          lavapipeIcd = "${lib.getLib pkgs.mesa}/share/vulkan/icd.d/lvp_icd.${icdArch}.json";
        in
        {
          default = pkgs.mkShell {
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.nasm
              pkgs.spirv-tools
            ];
            buildInputs = desktopLibs ++ gpuLibs;
            LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
            FONTCONFIG_FILE = "${fontsConf}";
            VK_DRIVER_FILES = lavapipeIcd;
            VK_ICD_FILENAMES = lavapipeIcd;
            WGPU_BACKEND = "vulkan";
            GALLIUM_OVERRIDE_CPU_CAPS = "avx";
            NIX_LDFLAGS = rpathFlags (desktopRpathLibs ++ gpuRpathLibs);
          };

          desktop = pkgs.mkShell {
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.nasm
              pkgs.spirv-tools
            ];
            buildInputs = desktopLibs;
            LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
            WATERUI_NIX_RPATH_LDFLAGS = rpathFlags desktopRpathLibs;
          };

          doctor = pkgs.mkShell {
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.spirv-tools
            ];
            buildInputs = doctorLibs;
            LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
            WATERUI_NIX_RPATH_LDFLAGS = rpathFlags doctorRpathLibs;
          };

          nasm = pkgs.mkShellNoCC {
            packages = [ pkgs.nasm ];
          };

          musl = pkgs.mkShellNoCC {
            packages = [
              pkgs.musl
              pkgs.musl.dev
              pkgs.pkg-config
            ];
            CC_x86_64_unknown_linux_musl = "musl-gcc";
          };

          gpu = pkgs.mkShell {
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = gpuLibs;
            WATERUI_NIX_MESA_LIB = "${lib.getLib pkgs.mesa}";
            WATERUI_NIX_RPATH_LDFLAGS = rpathFlags gpuRpathLibs;
            WGPU_BACKEND = "vulkan";
            GALLIUM_OVERRIDE_CPU_CAPS = "avx";
          };

          extra-valgrind = pkgs.mkShellNoCC {
            packages = [ pkgs.valgrind ];
          };

          extra-freetype = pkgs.mkShell {
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ pkgs.freetype ];
            WATERUI_NIX_RPATH_LDFLAGS = rpathFlags [ pkgs.freetype ];
          };

          extra-libclang = pkgs.mkShellNoCC {
            packages = [ pkgs.llvmPackages.libclang.lib ];
            LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
          };

          extra-xvfb = pkgs.mkShellNoCC {
            packages = [
              pkgs.xvfb-run
              pkgs.xorg-server
              pkgs.xauth
            ];
          };

          extra-cef = pkgs.mkShellNoCC {
            packages = cefRuntimeLibs;
            WATERUI_CEF_LIBRARY_PATH = lib.makeLibraryPath cefRuntimeLibs;
          };
        }
      );
    };
}
