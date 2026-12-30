class Goldbot < Formula
  desc "GoldBot terminal agent and Goldesk desktop client"
  homepage "https://github.com/GOLDhjy/GoldBot"
  version "1.3.4"

  on_macos do
    depends_on arch: :arm64
    url "https://github.com/GOLDhjy/GoldBot/releases/download/v1.3.4/goldbot-v1.3.4-macos-aarch64.tar.gz"
    sha256 "5c489fd57f2ad485a81e98221f1edc0a4cf4150b0b4cbf23236b77cbbf143f6b"
  end

  on_linux do
    url "https://github.com/GOLDhjy/GoldBot/releases/download/v1.3.4/goldbot-v1.3.4-linux-x86_64.tar.gz"
    sha256 "3e1a3c8cbf73a2d646943b5a953cc9e321211f6d5092a96b619afd592c34282b"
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
