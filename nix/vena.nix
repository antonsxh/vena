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
  autoPatchelfHook,
  blood,
}:

let
  version = (lib.importTOML ../rust/Cargo.toml).package.version;

  library = rustPlatform.buildRustPackage {
    pname = "vena-ffi";
    inherit version;
    src = ../rust;
    cargoLock.lockFile = ../rust/Cargo.lock;
    nativeBuildInputs = [ cmake ];
    dontUseCmakeConfigure = true;
    # nixpkgs asks for the system's cryptography and SQLite; vena is tested with the bundled ones,
    # which end up inside the library.
    preBuild = "unset AWS_LC_SYS_USE_SYSTEM LIBSQLITE3_SYS_USE_PKG_CONFIG";
    # CI runs the tests; here they would compile the crate a second time.
    doCheck = false;
  };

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
