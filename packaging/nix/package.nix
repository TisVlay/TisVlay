{
  lib,
  rustPlatform,
  callPackage,
  cargo-about,
  pkg-config,
  dbus,
  pipewire,
  gettext,
  glibcLocalesUtf8,
  makeDesktopItem,
  copyDesktopItems,
  installShellFiles,
  # Cargo profile for the shipped binaries. `release` builds fastest, for
  # hosts that compile tisvlay themselves (the module's default package,
  # the overlay); the flake's own package passes `dist`, the smaller
  # profile CI builds once for tisvlay.cachix.org (Cargo.toml has both).
  cargoProfile ? "release",
}:

rustPlatform.buildRustPackage (finalAttrs: {
  pname = "tisvlay";
  # The workspace version, so a release bump (`release-plz update`) needs no
  # edit here.
  version = (builtins.fromTOML (builtins.readFile ../../Cargo.toml)).workspace.package.version;

  buildType = cargoProfile;
  # The test suite builds under cargo's `test` profile (nixpkgs passes no
  # profile flag for "debug"), as `just test` and CI's do: the GUI tests
  # find elements through Slint debug info, which the shipped profiles
  # leave out, and overflow checks and debug assertions stay on.
  checkType = "debug";

  # Only what the build and its tests read, so the source hash, and with it
  # the output path tisvlay.cachix.org serves, is the same however the repo
  # was fetched: a GitHub tarball carries the docs' Git LFS images, a git
  # checkout their pointer files.
  src = lib.fileset.toSource {
    root = ../..;
    fileset = lib.fileset.intersection (lib.fileset.fromSource (lib.cleanSource ../..)) (
      lib.fileset.unions [
        ../../Cargo.toml
        ../../Cargo.lock
        ../../.cargo
        ../../crates
        # The tray's sample settings file, which its tests hold to the
        # defaults.
        ../../docs/configs/tray.toml
        # The metainfo the package installs.
        ../../packaging/freedesktop/io.github.tisvlay.TisVlay.metainfo.xml
        ../../packaging/licensing
        ../../packaging/systemd
      ]
    );
  };

  cargoLock = {
    lockFile = ../../Cargo.lock;
    # The workspace's `[patch.crates-io]` linux-cec fork, one hash for the
    # repository at its `rev`; move it with the `rev`.
    outputHashes."linux-cec-0.2.1" = "sha256-umZXpc9J5a6IPOIxhmvCGglnvVMo7SNKqzSxYqWScb0=";
  };

  # tisvlay-gui dlopens Slint's femtovg + winit runtime libs;
  # `tisvlay`'s session and greeter services dlopen libwayland-client.so
  # via wayland-sys for their ext-idle-notify idle watchers. patchelf doesn't
  # see dlopen targets, so they don't end up on the default rpath — splice
  # them on explicitly in postFixup and disable the default patchelf pass
  # so it doesn't strip them back out. The session/greeter technically only
  # need wayland; sharing the GUI's lib set keeps the rpath plumbing
  # single-sourced (the unused entries are stat()'d once at startup
  # and the libs are already in the closure). The set is shared with
  # flake.nix's dev shell via slint-runtime.nix.
  rpathLibs = callPackage ./slint-runtime.nix { };

  nativeBuildInputs = [
    # build.rs (tisvlay-gui-app) and preBuild both invoke cargo-about for
    # the same THIRD-PARTY-LICENSES.html — embedded in the binary and
    # installed to share/doc/ respectively. The pinned one, or the Slint
    # crates' license text can go missing (./cargo-about.nix).
    (callPackage ./cargo-about.nix { inherit cargo-about; })
    pkg-config
    # Setup-hook that copies `desktopItems` into $out/share/applications/.
    copyDesktopItems
    # Provides installShellCompletion, used in postInstall.
    installShellFiles
    # msgfmt: it compiles the tray's translations in postInstall and, in
    # the check phase, the catalog the tray's lookup test reads.
    gettext
  ];

  # GUI desktop entry. Generated via makeDesktopItem (the
  # schema-validated nixpkgs helper) rather than hand-rolling
  # the file or inlining a string in module.nix — `.desktop`
  # entries are application metadata, not system policy, and
  # this is the universal convention. Mirrors the static
  # packaging/freedesktop/io.github.tisvlay.TisVlay.desktop used verbatim
  # by nfpm .deb / .rpm builds; the two are kept in sync by
  # hand (drift visible at code-review time).
  #
  # `exec` stays relative — environment.systemPackages adds the
  # package's bin/ to /run/current-system/sw/bin/, which is on
  # the user's $PATH, and freedesktop launchers consult $PATH
  # for relative Exec entries.
  desktopItems = [
    (makeDesktopItem {
      name = "io.github.tisvlay.TisVlay";
      desktopName = "TisVlay";
      genericName = "TV Display Control";
      comment = "Control connected TVs from the desktop";
      exec = "tisvlay-gui";
      tryExec = "tisvlay-gui";
      # Freedesktop icon-theme name (no bundled artwork yet — the
      # tray uses the same placeholder). Swap to a packaged
      # icon name when custom art lands.
      icon = "video-display";
      categories = [
        "Settings"
        "HardwareSettings"
      ];
      keywords = [
        "tv"
        "television"
        "remote"
        "control"
      ];
      startupNotify = true;
      startupWMClass = "io.github.tisvlay.TisVlay";
      dbusActivatable = true;
      # Emits SingleMainWindow=true per spec 1.5. The helper also
      # writes Version=1.5 automatically, so neither needs an
      # extraConfig override.
      singleMainWindow = true;
      implements = [ "org.freedesktop.Application" ];
    })
  ];

  # pipewire: its `libspa-0.2` pkg-config entry gives the SPA plugin dir
  # the session's PipeWire client loads its support plugin from; the
  # build bakes that store path in, which keeps pipewire in the closure.
  buildInputs = finalAttrs.rpathLibs ++ [ pipewire ];

  nativeCheckInputs = [
    dbus
  ];

  # The test binaries dlopen the same libraries as the shipped ones (the
  # wayland tests load libwayland-client.so), but postFixup's rpath splice
  # only reaches $out/bin, so put the set on the loader path for the tests.
  #
  # The locale archive gives the tray's test of a real catalog lookup a
  # locale that isn't C, where glibc reads no catalog.
  preCheck = ''
    export LOCALE_ARCHIVE="${glibcLocalesUtf8}/lib/locale/locale-archive"
    export LD_LIBRARY_PATH="${lib.makeLibraryPath finalAttrs.rpathLibs}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
  '';

  # cargo-about reads only the vendored sources, so it runs as is in the
  # sandbox, with no network.
  preBuild = ''
    cargo about generate \
      --config packaging/licensing/about.toml \
      --workspace --all-features --locked --fail \
      packaging/licensing/about.html.hbs \
      -o packaging/licensing/THIRD-PARTY-LICENSES.html
  '';

  # Match the nfpm /usr/share/doc/tisvlay/ layout so the GUI's
  # current_exe()-relative path resolution finds the file.
  #
  # The D-Bus session activation file installs from the static
  # template + substituteInPlace because dbus-daemon execs the
  # `Exec=` line literally without consulting $PATH, so the
  # template's `/usr/bin/tisvlay-gui` (correct on Debian /
  # Fedora) would ENOENT on NixOS. `--replace-fail` makes the
  # package build fail loudly if the static template's Exec
  # format drifts — no silent breakage.
  postInstall = ''
    install -Dm0644 packaging/licensing/NOTICE -t $out/share/doc/tisvlay/
    install -Dm0644 packaging/licensing/THIRD-PARTY-LICENSES.html -t $out/share/doc/tisvlay/
    install -Dm0644 packaging/systemd/io.github.tisvlay.TisVlay.service -t $out/share/dbus-1/services/

    substituteInPlace $out/share/dbus-1/services/io.github.tisvlay.TisVlay.service \
      --replace-fail 'Exec=/usr/bin/tisvlay-gui' "Exec=$out/bin/tisvlay-gui"

    # What a software center shows of the window, as the other packages
    # install it.
    install -Dm0644 packaging/freedesktop/io.github.tisvlay.TisVlay.metainfo.xml -t $out/share/metainfo/

    # Shell completions. Regenerated here from the just-installed binary
    # rather than reading the nfpm-side packaging/completions/ (gitignored,
    # absent in the sandbox). The registration is a shell-name-only
    # template, so this matches the .deb/.rpm output; installShellCompletion
    # places each under the shell's autoload dir with the right name. The
    # pinned bare-`tisvlay` callback resolves on the user's PATH.
    installShellCompletion --cmd tisvlay \
      --bash <(COMPLETE=bash $out/bin/tisvlay) \
      --zsh <(COMPLETE=zsh $out/bin/tisvlay) \
      --fish <(COMPLETE=fish $out/bin/tisvlay)

    # The tray's translations, where it looks for them: share/locale under
    # its own prefix. The loop is `just i18n-compile`'s, which the sandbox
    # can't run; a catalog that doesn't pass the check fails the build.
    for po in crates/tisvlay-tray/lang/*/LC_MESSAGES/tisvlay-tray.po; do
      [ -f "$po" ] || continue
      messages="$out/share/locale/$(basename "$(dirname "$(dirname "$po")")")/LC_MESSAGES"
      mkdir -p "$messages"
      msgfmt --check -o "$messages/tisvlay-tray.mo" "$po"
    done
  '';

  postFixup = ''
    patchelf --add-rpath "${lib.makeLibraryPath finalAttrs.rpathLibs}" \
      $out/bin/tisvlay-gui \
      $out/bin/tisvlay
  '';
  dontPatchELF = true;

  # Build scoping comes from `workspace.default-members` in the root
  # Cargo.toml (the shipping binary set) — buildRustPackage's bare
  # `cargo build` picks it up, so the crate list lives in one place
  # instead of being repeated here as `-p` flags. Without it the default
  # build would also compile the dev-only crates (tisvlay-mock /
  # tisvlay-test).

  # Most consumers build from source (only release builds of the flake's
  # own package are in the binary cache), so the checkPhase would re-run,
  # from scratch, the same suite CI already gates on, compiling far more
  # than the shipping build (the dev-only crates plus every feature). Skip
  # it here; `checks.tests` in flake.nix flips doCheck back on for
  # `nix flake check`, keeping the flags below exercised.
  doCheck = false;

  useNextest = true;

  # Tests opt back into the full workspace: `--workspace` because
  # `default-members` would otherwise narrow the default `cargo test` to
  # the shipping binaries, and the dev-only crates' tests (which need the
  # `mock` and other test-only features) are still wanted here.
  cargoTestFlags = [
    "--workspace"
    "--all-features"
  ];

  meta = {
    description = "TV Display control for Linux";
    homepage = "https://github.com/TisVlay/TisVlay";
    changelog = "https://github.com/TisVlay/TisVlay/releases";
    license = lib.licenses.asl20;
    maintainers = [
      {
        name = "ruffsl";
        github = "ruffsl";
      }
    ];
    platforms = lib.platforms.linux;
    mainProgram = "tisvlay";
  };
})
