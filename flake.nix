{
  description = "Ephemera Linux DVR";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  inputs.rust-overlay = {
    url = "github:oxalica/rust-overlay/cd348bd66904e06aa4b086710f02488146d47b65";
    inputs.nixpkgs.follows = "nixpkgs";
  };
  # The same revision as curiosa-video in crates/desktop/Cargo.toml.
  inputs.curiosa = {
    url = "github:ladysharkyshark/curiosa/e5193c9cd051b235fe63a042f8790fe49d04054b";
    flake = false;
  };

  outputs = { nixpkgs, rust-overlay, curiosa, ... }:
    let
      pkgs = import nixpkgs {
        system = "x86_64-linux";
        overlays = [ rust-overlay.overlays.default ];
      };
      # The daemon and its tests run without a desktop session.
      workspaceTools = with pkgs; [
        rust-bin.stable."1.101.0".default git coreutils pkg-config sqlite
      ];
      # Headless shells can run loopback HTTP and SSE tests with Python's standard library.
      headlessTools = workspaceTools ++ [ pkgs.python3 ];
      benchmarkFont = "${pkgs.dejavu_fonts}/share/fonts/truetype/DejaVuSansMono.ttf";
      gst = pkgs.gst_all_1;
      # Curiosa's Wayland sink fixes surface clipping and a shutdown race
      # in the pinned GStreamer. Build only that plugin.
      sink = pkgs.stdenv.mkDerivation {
        pname = "gst-ephemera-wayland";
        inherit (gst.gst-plugins-bad) version src;
        patches = [
          "${curiosa}/nix/waylandsink-race.patch"
          "${curiosa}/nix/waylandsink-clip.patch"
        ];
        nativeBuildInputs = with pkgs; [ meson ninja pkg-config python3 wayland-scanner ];
        buildInputs = with pkgs; [
          gst.gstreamer gst.gst-plugins-base libdrm wayland wayland-protocols
        ];
        postPatch = "patchShebangs .";
        mesonAutoFeatures = "disabled";
        mesonFlags = [ "-Dwayland=enabled" ];
      };
      # Only the headless playback tests and experiments need Python GI.
      python = pkgs.python3.withPackages (ps: [ ps.pygobject3 ps.gst-python ]);
      plugins = with gst; [
        sink gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad gst-libav
      ];
      desktopTools = with pkgs; [
        wayland libxkbcommon gst.gstreamer.bin
        # The desktop tests drive only a private compositor inside Weston.
        weston niri wtype wlrctl
      ];
      playback = {
        buildInputs = plugins;
        LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath (with pkgs; [ vulkan-loader wayland libxkbcommon ]);
        VK_DRIVER_FILES = "${pkgs.mesa}/share/vulkan/icd.d";
        GIO_EXTRA_MODULES = "${pkgs.glib-networking}/lib/gio/modules";
        LIBVA_DRIVERS_PATH = "${pkgs.mesa}/lib/dri";
        LIBGL_DRIVERS_PATH = "${pkgs.mesa}/lib/dri";
        GBM_BACKENDS_PATH = "${pkgs.mesa}/lib/gbm";
        __EGL_VENDOR_LIBRARY_DIRS = "${pkgs.mesa}/share/glvnd/egl_vendor.d";
        PYTHONPATH = "${python}/${pkgs.python3.sitePackages}";
        # GStreamer and GLib default to their bin outputs in this pin.
        GST_PLUGIN_SYSTEM_PATH_1_0 = pkgs.lib.makeSearchPath "lib/gstreamer-1.0"
          (map pkgs.lib.getLib plugins);
        GI_TYPELIB_PATH = pkgs.lib.makeSearchPath "lib/girepository-1.0"
          (map pkgs.lib.getLib (plugins ++ [ pkgs.glib pkgs.gobject-introspection ]));
      };
    in {
      devShells.x86_64-linux.kick = pkgs.mkShell {
        packages = headlessTools ++ (with pkgs; [ dejavu_fonts firefox ffmpeg-full ruff ]);
        EPHEMERA_BENCHMARK_FONT = benchmarkFont;
      };

      # Guest WebSocket capture and SQLite history work without a media runtime.
      devShells.x86_64-linux.chat = pkgs.mkShell {
        packages = headlessTools;
      };

      # Capacity and retention tests need only Cargo and the journal tools.
      # rustix reads available space directly on the archive filesystem.
      devShells.x86_64-linux.storage = pkgs.mkShell {
        packages = workspaceTools;
      };

      devShells.x86_64-linux.ci = pkgs.mkShell (playback // {
        packages = workspaceTools ++ desktopTools ++ [ python pkgs.dejavu_fonts pkgs.ffmpeg ];
        EPHEMERA_BENCHMARK_FONT = benchmarkFont;
      });

      # The physical playback check uses the host compositor and sound server.
      devShells.x86_64-linux.hardware = pkgs.mkShell (playback // {
        packages = headlessTools ++ (with pkgs; [ wayland libxkbcommon gst.gstreamer.bin ffmpeg ]);
      });

      devShells.x86_64-linux.default = pkgs.mkShell (playback // {
        packages = (with pkgs; [
          python
          codex dejavu_fonts ffmpeg-full ruff
          gobject-introspection
        ]) ++ desktopTools ++ workspaceTools;
        EPHEMERA_BENCHMARK_FONT = benchmarkFont;
      });
    };
}
