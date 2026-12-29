class Ytcli < Formula
  desc "Light terminal YouTube player with video drawn in the terminal"
  homepage "https://github.com/tarilka0gg/ytcli"
  url "https://github.com/tarilka0gg/ytcli/archive/refs/tags/v1.1.1.tar.gz"
  sha256 "6682a05ef9fc0c42c287ea5f6bcfa64a70f94ec962f83296fd0b1a418182e8d2"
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
