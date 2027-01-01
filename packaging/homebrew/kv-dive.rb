class KvDive < Formula
  desc "Native Rust full-duplex voice, chat, and 18-tool MCP desktop agent"
  homepage "https://github.com/kvmem/kvdive"
  version "0.5.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/kvmem/kvdive/releases/download/v#{version}/kv-dive-v#{version}-macos-arm64.tar.gz"
      sha256 "85a9c3785e315e58fe1832c11313289db3db3ee071af58a4b388cc142c95f222"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/kvmem/kvdive/releases/download/v#{version}/kv-dive-v#{version}-linux-x86_64.tar.gz"
      sha256 "f45f3d7ff64fabb6f80daec1cd7ca2c14bc1641398f0eb2622d1228cb051f825"
    end
  end

  def install
    bin.install "kv-dive"
    pkgshare.install "KV-Dive.settings.example.json" if File.exist?("KV-Dive.settings.example.json")
    doc.install "README.md", "README.zh-CN.md", "CHANGELOG.md", "LICENSE", "THIRD_PARTY_NOTICES.md"
  end

  def caveats
    <<~EOS
      Quick start (zero local GPU required):
        kv-dive init --preset deepseek --yes
        kv-dive mcp-config --client claude-code --install   # or: codex | cursor | windsurf
        kv-dive doctor

      On macOS, grant Accessibility & Screen Recording permissions to your terminal
      in System Settings -> Privacy & Security, then restart the terminal.
    EOS
  end

  test do
    assert_match "kv-dive #{version}", shell_output("#{bin}/kv-dive --version")
  end
end
