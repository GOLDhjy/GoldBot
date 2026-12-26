class Goldbot < Formula
  desc "GoldBot TUI Automation Agent"
  homepage "https://github.com/GOLDhjy/GoldBot"
  version "1.0.0"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/GOLDhjy/GoldBot/releases/download/v1.0.0/goldbot-v1.0.0-macos-aarch64.tar.gz"
      sha256 "68a7049023924967f572a1c3b50a9c70c2bf39f02d87368b241d2b27596fb991"
    else
      url "https://github.com/GOLDhjy/GoldBot/releases/download/v1.0.0/goldbot-v1.0.0-macos-x86_64.tar.gz"
      sha256 "1d4d1d1590bfab3fe63aab608011ba832f4361926cb63dd8e974bf6a19adb4b9"
    end
  end

  on_linux do
    url "https://github.com/GOLDhjy/GoldBot/releases/download/v1.0.0/goldbot-v1.0.0-linux-x86_64.tar.gz"
    sha256 "38d9978f5984147d769af1d2806c57abcdcd67d8647a3c257948004042e21761"
  end

  def install
    bin.install "goldbot"
    bin.install "goldesk" if File.file?("goldesk")
  end

  test do
    assert_match "GoldBot", shell_output("#{bin}/goldbot --help")
    assert_match "Goldesk #{version}", shell_output("#{bin}/goldesk --version") if (bin/"goldesk").exist?
  end
end
