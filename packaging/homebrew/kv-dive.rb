class KvDive < Formula
  desc "Native Rust full-duplex voice, chat, and 18-tool MCP desktop agent"
  homepage "https://github.com/kvmem/kvdive"
  version "0.6.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/kvmem/kvdive/releases/download/v#{version}/kv-dive-v#{version}-macos-arm64.tar.gz"
      sha256 "0544f20549cd5ef8cdb8f35a6548770268a9b755932848ebcbc884c289546c42"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/kvmem/kvdive/releases/download/v#{version}/kv-dive-v#{version}-linux-x86_64.tar.gz"
      sha256 "76b0625a28b344154a650e5784dea1d689b169061dc8bd9ba4138b3dc0407cb6"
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
