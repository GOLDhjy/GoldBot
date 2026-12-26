class Goldbot < Formula
  desc "GoldBot terminal agent and Goldesk desktop client"
  homepage "https://github.com/GOLDhjy/GoldBot"
  version "1.2.0"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/GOLDhjy/GoldBot/releases/download/v1.2.0/goldbot-v1.2.0-macos-aarch64.tar.gz"
      sha256 "8d92c8da68c04e44f0243d4b1d958eeae8ae55b3aaf9f5579cbc8a9fabb33300"
    else
      url "https://github.com/GOLDhjy/GoldBot/releases/download/v1.2.0/goldbot-v1.2.0-macos-x86_64.tar.gz"
      sha256 "0e4dfd5b9be13003a622773f5e7444fbe826b3156d6073b978d3e605ace497b4"
    end
  end

  on_linux do
    url "https://github.com/GOLDhjy/GoldBot/releases/download/v1.2.0/goldbot-v1.2.0-linux-x86_64.tar.gz"
    sha256 "15cf6446bbefcca9518d0a6a4c08dfb11da735838ed9cabcc34b79c37d1cb379"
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
