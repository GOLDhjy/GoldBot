class Goldbot < Formula
  desc "GoldBot terminal agent and Goldesk desktop client"
  homepage "https://github.com/GOLDhjy/GoldBot"
  version "1.3.8"

  on_macos do
    depends_on arch: :arm64
    url "https://github.com/GOLDhjy/GoldBot/releases/download/v1.3.8/goldbot-v1.3.8-macos-aarch64.tar.gz"
    sha256 "e1190718dde7b46408c9ddb611502846aa41e25599c8f27229d6616cfc738863"
  end

  on_linux do
    url "https://github.com/GOLDhjy/GoldBot/releases/download/v1.3.8/goldbot-v1.3.8-linux-x86_64.tar.gz"
    sha256 "58522b17fed831c959ed36509ee77ddb97afd59862cbe205f480911032c4ddb2"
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
