# The Blood compiler, as released. Keep the version in step with package.blood.
{
  lib,
  stdenv,
  fetchurl,
  fetchFromGitHub,
  autoPatchelfHook,
  makeWrapper,
  clang,
}:

let
  version = "0.0.22";

  release =
    {
      x86_64-linux = {
        name = "linux-x86_64";
        hash = "sha256-8hiUUldZZ/ANdU6KnGfcapFfnY6BELZVFNz1JUfiC3s=";
      };
      aarch64-linux = {
        name = "linux-arm64";
        hash = "sha256-KkART/E3CX6jkQNR+IWXYnEq9WfV1Dh8z5LtFQcdpGg=";
      };
    }
    .${stdenv.hostPlatform.system};

  compiler = stdenv.mkDerivation {
    pname = "blood-compiler";
    inherit version;

    src = fetchurl {
      url = "https://github.com/anomalyco/blood/releases/download/v${version}/blood-${version}-${release.name}.tar.gz";
      inherit (release) hash;
    };
    sourceRoot = ".";

    nativeBuildInputs = [ autoPatchelfHook ];
    dontConfigure = true;
    dontBuild = true;
    dontStrip = true;

    installPhase = ''
      runHook preInstall
      install -Dm755 -t $out/bin blood blood-dev
      runHook postInstall
    '';
  };
in
# The compiler takes only a standard library built by the very same program. Patched to run on
# NixOS it is another one, so it has to build its own.
stdenv.mkDerivation {
  pname = "blood";
  inherit version;

  src = fetchFromGitHub {
    owner = "anomalyco";
    repo = "blood";
    tag = "v${version}";
    hash = "sha256-cKTClYp7lGg7g7yUDybvZFtJP488VRgGp9hx7z3NXhI=";
  };

  nativeBuildInputs = [
    clang
    makeWrapper
  ];
  dontConfigure = true;
  dontStrip = true;

  buildPhase = ''
    runHook preBuild
    export HOME=$TMPDIR BLOOD_CC=${lib.getExe clang}
    mkdir -p $out/lib/blood
    ${compiler}/bin/blood build --std-store $out/lib/blood/std-store
    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    makeWrapper ${compiler}/bin/blood $out/bin/blood \
      --set-default BLOOD_STD_STORE $out/lib/blood/std-store
    runHook postInstall
  '';

  # It is checked by its hash as well.
  dontFixup = true;

  meta = {
    description = "Compiler of the Blood language";
    homepage = "https://github.com/anomalyco/blood";
    license = lib.licenses.mit;
    mainProgram = "blood";
    platforms = [
      "x86_64-linux"
      "aarch64-linux"
    ];
    sourceProvenance = [ lib.sourceTypes.binaryNativeCode ];
  };
}
