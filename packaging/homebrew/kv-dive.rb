class KvDive < Formula
  desc "Native Rust full-duplex voice, chat, and 18-tool MCP desktop agent"
  homepage "https://github.com/kvmem/kvdive"
  version "0.3.2"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/kvmem/kvdive/releases/download/v#{version}/kv-dive-v#{version}-macos-arm64.tar.gz"
      sha256 "7667eaf541e17c0ceb608441ea06c79c063ce87ee6daa567125a9c5c8584677a"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/kvmem/kvdive/releases/download/v#{version}/kv-dive-v#{version}-linux-x86_64.tar.gz"
      sha256 "7419a08ce303bb0a65e9ab2b7832280a6d1ca67d1ca3b3a84cee5db8afff11b2"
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
