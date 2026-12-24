# The Blood compiler, as released. Keep the version in step with package.blood.
{
  lib,
  stdenv,
  fetchurl,
  autoPatchelfHook,
}:

let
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
in
stdenv.mkDerivation (finalAttrs: {
  pname = "blood";
  version = "0.0.22";

  src = fetchurl {
    url = "https://github.com/anomalyco/blood/releases/download/v${finalAttrs.version}/blood-${finalAttrs.version}-${release.name}.tar.gz";
    inherit (release) hash;
  };
  sourceRoot = ".";

  nativeBuildInputs = [ autoPatchelfHook ];
  dontConfigure = true;
  dontBuild = true;
  dontStrip = true;

  # The compiler looks for its standard library beside itself.
  installPhase = ''
    runHook preInstall
    mkdir -p $out/lib/blood $out/bin
    cp -r . $out/lib/blood
    ln -s $out/lib/blood/blood $out/bin/blood
    runHook postInstall
  '';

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
})
