{
  description = "Ephemera Linux DVR experiments";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs = { nixpkgs, ... }:
    let
      pkgs = nixpkgs.legacyPackages.x86_64-linux;
      gst = pkgs.gst_all_1;
      python = pkgs.python3.withPackages (ps: [ ps.pygobject3 ps.gst-python ]);
      plugins = with gst; [
        gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad gst-libav
      ];
    in {
      devShells.x86_64-linux.default = pkgs.mkShell {
        packages = (with pkgs; [
          python
          codex git coreutils rustc cargo rustfmt clippy pkg-config ffmpeg-full ruff
          gobject-introspection
        ]) ++ plugins;
        PYTHONPATH = "${python}/${pkgs.python3.sitePackages}";
        GST_PLUGIN_SYSTEM_PATH_1_0 = pkgs.lib.makeSearchPath "lib/gstreamer-1.0" plugins;
        GI_TYPELIB_PATH = pkgs.lib.makeSearchPath "lib/girepository-1.0"
          (plugins ++ [ pkgs.glib pkgs.gobject-introspection ]);
      };
    };
}
