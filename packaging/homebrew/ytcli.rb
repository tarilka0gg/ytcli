class Ytcli < Formula
  desc "Light terminal YouTube player with video drawn in the terminal"
  homepage "https://github.com/tarilka0gg/ytcli"
  url "https://github.com/tarilka0gg/ytcli/archive/refs/tags/v1.1.0.tar.gz"
  sha256 "306444df0416b3d7f9acf866ff6290b9275811b222062a96aadbe5a5fd24439d"
  license "MIT"

  depends_on "pkgconf" => :build
  depends_on "rust" => :build
  depends_on "alsa-lib"
  depends_on "deno"
  depends_on "ffmpeg"
  depends_on :linux
  depends_on "yt-dlp"

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "terminal YouTube player", shell_output("#{bin}/yt --help")
  end
end
