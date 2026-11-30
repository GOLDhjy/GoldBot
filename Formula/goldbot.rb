class Goldbot < Formula
  desc "GoldBot TUI Automation Agent"
  homepage "https://github.com/GOLDhjy/GoldBot"
  version "0.10.8"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/GOLDhjy/GoldBot/releases/download/v0.10.8/goldbot-v0.10.8-macos-aarch64.tar.gz"
      sha256 "bde75d53f7b3bd9745481ccc6913fba856cd1dc0ccd780edd269131123624ab0"
    else
      url "https://github.com/GOLDhjy/GoldBot/releases/download/v0.10.8/goldbot-v0.10.8-macos-x86_64.tar.gz"
      sha256 "3a5256d94f88fc7e20ef4fe2d509eeebd4b5414df93420b1f6e48d6dec3ec9f9"
    end
  end

  on_linux do
    url "https://github.com/GOLDhjy/GoldBot/releases/download/v0.10.8/goldbot-v0.10.8-linux-x86_64.tar.gz"
    sha256 "2c7034ff204cddf241bde8ff73c97fc7e65ce43270182c23b4b58bfd6dbbe776"
  end

  def install
    bin.install "goldbot"
  end

  test do
    assert_match "GoldBot", shell_output("#{bin}/goldbot --help")
  end
end
