class KvDive < Formula
  desc "Native Rust full-duplex voice, chat, and 18-tool MCP desktop agent"
  homepage "https://github.com/kvmem/kvdive"
  version "0.3.3"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/kvmem/kvdive/releases/download/v#{version}/kv-dive-v#{version}-macos-arm64.tar.gz"
      sha256 "8d54bbc3fb79bef87df698c9caedee6d24f1223214965fdc207cc61de90b8537"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/kvmem/kvdive/releases/download/v#{version}/kv-dive-v#{version}-linux-x86_64.tar.gz"
      sha256 "a16411d6df27febf81cb07143020b3651c65014bfc83883cae63548bec1f9107"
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
