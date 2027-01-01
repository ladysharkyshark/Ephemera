{
  description = "Ephemera Linux DVR";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs = { nixpkgs, ... }:
    let
      pkgs = nixpkgs.legacyPackages.x86_64-linux;
      # Keep headless workspace checks independent of the media and desktop runtimes.
      workspaceTools = with pkgs; [
        cargo rustc rustfmt clippy git coreutils pkg-config sqlite
      ];
      gst = pkgs.gst_all_1;
      # GStreamer bindings are only used by the playback experiments.
      python = pkgs.python3.withPackages (ps: [ ps.pygobject3 ps.gst-python ]);
      plugins = with gst; [
        gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad gst-libav
      ];
    in {
      devShells.x86_64-linux.kick = pkgs.mkShell {
        packages = workspaceTools ++ (with pkgs; [ firefox ffmpeg-full python3 ruff ]);
      };

      devShells.x86_64-linux.ci = pkgs.mkShell {
        packages = workspaceTools ++ [ pkgs.python3 ];
      };

      devShells.x86_64-linux.default = pkgs.mkShell {
        packages = (with pkgs; [
          python
          codex ffmpeg-full ruff
          gobject-introspection
        ]) ++ plugins ++ workspaceTools;
        PYTHONPATH = "${python}/${pkgs.python3.sitePackages}";
        GST_PLUGIN_SYSTEM_PATH_1_0 = pkgs.lib.makeSearchPath "lib/gstreamer-1.0" plugins;
        GI_TYPELIB_PATH = pkgs.lib.makeSearchPath "lib/girepository-1.0"
          (plugins ++ [ pkgs.glib pkgs.gobject-introspection ]);
      };
    };
}
