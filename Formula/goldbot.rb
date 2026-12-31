class Goldbot < Formula
  desc "GoldBot terminal agent and Goldesk desktop client"
  homepage "https://github.com/GOLDhjy/GoldBot"
  version "1.3.5"

  on_macos do
    depends_on arch: :arm64
    url "https://github.com/GOLDhjy/GoldBot/releases/download/v1.3.5/goldbot-v1.3.5-macos-aarch64.tar.gz"
    sha256 "be5eddb0a741f92aa886bffa6e11b1dd27c73f25872fcdfd3ca1ce1487981a91"
  end

  on_linux do
    url "https://github.com/GOLDhjy/GoldBot/releases/download/v1.3.5/goldbot-v1.3.5-linux-x86_64.tar.gz"
    sha256 "79a5821f16a19276a4a452422c8bf8b6e99818485b68d2150e3a8ba965fac7b8"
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
