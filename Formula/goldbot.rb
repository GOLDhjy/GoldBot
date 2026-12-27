class Goldbot < Formula
  desc "GoldBot terminal agent and Goldesk desktop client"
  homepage "https://github.com/GOLDhjy/GoldBot"
  version "1.3.2"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/GOLDhjy/GoldBot/releases/download/v1.3.2/goldbot-v1.3.2-macos-aarch64.tar.gz"
      sha256 "cf8555d2d8d9df0756f1aaa1398577b265d7408663f42793cb869f2ff5ba6616"
    else
      url "https://github.com/GOLDhjy/GoldBot/releases/download/v1.3.2/goldbot-v1.3.2-macos-x86_64.tar.gz"
      sha256 "95bca058028ce98e2f4eeee5ac603329055ad362bd4eab6547fe2d46560764d5"
    end
  end

  on_linux do
    url "https://github.com/GOLDhjy/GoldBot/releases/download/v1.3.2/goldbot-v1.3.2-linux-x86_64.tar.gz"
    sha256 "ba7c833086c25060baaebbc9178084c785f09c1b1ccca08b7ddb12ed9da5ef4b"
  end

  def install
    bin.install "goldbot", "goldesk"
  end

  test do
    assert_match "GoldBot", shell_output("#{bin}/goldbot --help")
    assert_match "Goldesk #{version}", shell_output("#{bin}/goldesk --version")
    assert_match "Goldesk #{version}", shell_output("#{bin}/goldbot gui --version")
  end
end
