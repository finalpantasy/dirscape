# Homebrew formula for the prebuilt Dirscape release.
#   brew tap finalpantasy/dirscape https://github.com/finalpantasy/dirscape
#   brew install dirscape
class Dirscape < Formula
  desc "Disk space analyzer and instant file search with a CLI, GPU UI and MCP server"
  homepage "https://github.com/finalpantasy/dirscape"
  version "0.1.0"
  license :cannot_represent

  on_macos do
    on_arm do
      url "https://github.com/finalpantasy/dirscape/releases/download/v0.1.0/dirscape-v0.1.0-aarch64-apple-darwin.tar.gz"
      sha256 "acf4b68ded8c0f862e8c29696323271a2b8b35d0dcd3261ec1cd6a718ff4c532"
    end
    on_intel do
      url "https://github.com/finalpantasy/dirscape/releases/download/v0.1.0/dirscape-v0.1.0-x86_64-apple-darwin.tar.gz"
      sha256 "d771c6bc37e5d3d65ad656b5d857e50a8aa3528e4cfa97747a4b80d17e486fa0"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/finalpantasy/dirscape/releases/download/v0.1.0/dirscape-v0.1.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "a3ab96efaa4dd5e2e712d32c6be45dcf81daa689be201efac60d3f17d50a409e"
    end
  end

  def install
    bin.install "ds", "dirscape", "dirscape-ui", "dirscape-svc"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/ds --version")
  end
end
