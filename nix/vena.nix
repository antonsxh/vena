# Vena from source: the Matrix library with Cargo, then the program with Blood.
{
  lib,
  stdenv,
  stdenvNoCC,
  rustPlatform,
  cmake,
  clang,
  git,
  cacert,
  zstd,
  autoPatchelfHook,
  blood,
}:

let
  version = (lib.importTOML ../rust/Cargo.toml).package.version;

  # What both halves of the library are built with. Cargo takes over what the first one built only
  # if nothing differs: not these, not the folder of the source, not that of the vendored crates.
  rust = {
    inherit version;
    cargoLock.lockFile = ../rust/Cargo.lock;
    nativeBuildInputs = [
      cmake
      zstd
    ];
    dontUseCmakeConfigure = true;
    # nixpkgs asks for the system's cryptography and SQLite; vena is tested with the bundled ones,
    # which end up inside the library.
    preBuild = "unset AWS_LC_SYS_USE_SYSTEM LIBSQLITE3_SYS_USE_PKG_CONFIG";
    # CI runs the tests; here they would compile the crate a second time.
    doCheck = false;
  };

  # What decides how the dependencies come out, and more if asked for.
  rustSource =
    more:
    lib.fileset.toSource {
      root = ../rust;
      fileset = lib.fileset.unions (
        [
          ../rust/Cargo.toml
          ../rust/Cargo.lock
          ../rust/.cargo
          ../rust/vendor
        ]
        ++ more
      );
    };

  # The Matrix SDK and the rest, built with an empty crate in place of ours, so that a change of our
  # own sources leaves them as they are.
  dependencies = rustPlatform.buildRustPackage (
    rust
    // {
      pname = "vena-ffi-dependencies";
      src = rustSource [ ];
      postPatch = ''
        mkdir src
        touch src/lib.rs
      '';
      # An archive keeps the modification times, which Cargo goes by and the store does not keep.
      # The empty crate is left out, so that it is never taken for ours.
      installPhase = ''
        runHook preInstall
        find target -depth \( -name 'vena-ffi*' -o -name '*vena_ffi*' \) -exec rm -rf {} +
        mkdir $out
        tar --zstd -cf $out/target.tar.zst target
        runHook postInstall
      '';
      dontFixup = true;
    }
  );

  library = rustPlatform.buildRustPackage (
    rust
    // {
      pname = "vena-ffi";
      src = rustSource [ ../rust/src ];
      # Cargo rebuilds what has files newer than its last build. The vendored crates were copied
      # just now, so they get the store's time back; ours get the present one.
      preBuild = ''
        ${rust.preBuild}
        tar --zstd -xf ${dependencies}/target.tar.zst
        find "$NIX_BUILD_TOP/$(stripHash "$cargoDeps")" -exec touch -h -d @1 {} +
        find src -type f -exec touch {} +
      '';
    }
  );

  # The Blood packages in package.lock. A new Blood version changes this hash.
  packages = stdenvNoCC.mkDerivation {
    name = "vena-blood-packages-${blood.version}";
    src = lib.fileset.toSource {
      root = ../.;
      fileset = lib.fileset.unions [
        ../package.blood
        ../package.lock
        ../src
      ];
    };
    nativeBuildInputs = [
      blood
      git
      cacert
    ];
    buildPhase = ''
      export HOME=$TMPDIR BLOOD_PKG_CACHE=$TMPDIR/packages
      mkdir $BLOOD_PKG_CACHE $out
      blood pkg fetch
      # Git's copies are never twice the same, and not needed again.
      rm -rf $BLOOD_PKG_CACHE/git $BLOOD_PKG_CACHE/ffi-symbols
      cp -r $BLOOD_PKG_CACHE/. $out
    '';
    dontInstall = true;
    dontFixup = true;
    outputHashMode = "recursive";
    outputHashAlgo = "sha256";
    outputHash = "sha256-o9IChJ0wrcul14uaM4fMP2TJ88WTVBn8oY8ySwE4nCQ=";
  };
in
stdenv.mkDerivation {
  pname = "vena";
  inherit version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../package.blood
      ../package.lock
      ../src
      ../README.md
      ../LICENSE
    ];
  };

  nativeBuildInputs = [
    blood
    clang
    git
    autoPatchelfHook
  ];
  buildInputs = [ stdenv.cc.cc.lib ];

  buildPhase = ''
    runHook preBuild
    export HOME=$TMPDIR BLOOD_OFFLINE=1 BLOOD_CC=${lib.getExe clang}
    # Blood writes to its cache.
    cp -r --no-preserve=mode ${packages} $TMPDIR/packages
    export BLOOD_PKG_CACHE=$TMPDIR/packages
    mkdir native
    cp ${library}/lib/libvena_ffi.a native/
    blood build -o vena
    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    install -Dm755 vena $out/bin/vena
    install -Dm644 -t $out/share/doc/vena README.md LICENSE
    runHook postInstall
  '';

  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck
    [ "$($out/bin/vena --version)" = "vena ${version}" ]
    runHook postInstallCheck
  '';

  # Apart, for CI to keep.
  passthru = { inherit dependencies; };

  meta = {
    description = "Headless, end-to-end encrypted Matrix client for agents";
    homepage = "https://github.com/antonsxh/vena";
    license = lib.licenses.mit;
    mainProgram = "vena";
    platforms = [
      "x86_64-linux"
      "aarch64-linux"
    ];
  };
}
