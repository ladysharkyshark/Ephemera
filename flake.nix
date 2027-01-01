{
  description = "Ephemera Linux DVR";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs = { nixpkgs, ... }:
    let
      pkgs = nixpkgs.legacyPackages.x86_64-linux;
      # The daemon and its tests run without a desktop session.
      workspaceTools = with pkgs; [
        cargo rustc rustfmt clippy git coreutils pkg-config sqlite
      ];
      # Headless shells can run loopback HTTP and SSE tests with Python's standard library.
      headlessTools = workspaceTools ++ [ pkgs.python3 ];
      gst = pkgs.gst_all_1;
      # Only the headless playback tests and experiments need Python GI.
      python = pkgs.python3.withPackages (ps: [ ps.pygobject3 ps.gst-python ]);
      plugins = with gst; [
        gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad gst-libav
      ];
      playback = {
        PYTHONPATH = "${python}/${pkgs.python3.sitePackages}";
        # GStreamer and GLib default to their bin outputs in this pin.
        GST_PLUGIN_SYSTEM_PATH_1_0 = pkgs.lib.makeSearchPath "lib/gstreamer-1.0"
          (map pkgs.lib.getLib plugins);
        GI_TYPELIB_PATH = pkgs.lib.makeSearchPath "lib/girepository-1.0"
          (map pkgs.lib.getLib (plugins ++ [ pkgs.glib pkgs.gobject-introspection ]));
      };
    in {
      devShells.x86_64-linux.kick = pkgs.mkShell {
        packages = headlessTools ++ (with pkgs; [ firefox ffmpeg-full ruff ]);
      };

      # Guest WebSocket capture and SQLite history work without a media runtime.
      devShells.x86_64-linux.chat = pkgs.mkShell {
        packages = headlessTools;
      };

      devShells.x86_64-linux.ci = pkgs.mkShell (playback // {
        packages = workspaceTools ++ plugins ++ [ python pkgs.ffmpeg ];
      });

      devShells.x86_64-linux.default = pkgs.mkShell (playback // {
        packages = (with pkgs; [
          python
          codex ffmpeg-full ruff
          gobject-introspection
        ]) ++ plugins ++ workspaceTools;
      });
    };
}
