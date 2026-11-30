class Goldbot < Formula
  desc "GoldBot TUI Automation Agent"
  homepage "https://github.com/GOLDhjy/GoldBot"
  version "0.11.0"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/GOLDhjy/GoldBot/releases/download/v0.11.0/goldbot-v0.11.0-macos-aarch64.tar.gz"
      sha256 "8204319788d127529b1248aa1f76326e9c63580d1ca63d79639ffe45db0ad22a"
    else
      url "https://github.com/GOLDhjy/GoldBot/releases/download/v0.11.0/goldbot-v0.11.0-macos-x86_64.tar.gz"
      sha256 "305f8835a9433ae35089657e9fbdb52dc361dae519967fc21d9a57cca5a107f7"
    end
  end

  on_linux do
    url "https://github.com/GOLDhjy/GoldBot/releases/download/v0.11.0/goldbot-v0.11.0-linux-x86_64.tar.gz"
    sha256 "9425547d65695172564b43e1935557c2768d78b69b522a08f55e87e1ff070920"
  end

  def install
    bin.install "goldbot"
  end

  test do
    assert_match "GoldBot", shell_output("#{bin}/goldbot --help")
  end
end
