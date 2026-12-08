cask "usagebar" do
  version "0.2.7"
  sha256 "98db1fcfe4ce4ed6604469439575f05f02cc2151576d7dbe359fca12af58b916"

  url "https://github.com/abdelrahmanmagdii/usage-tracker/releases/download/v#{version}/UsageBar_#{version}_universal.dmg"
  name "UsageBar"
  desc "Codex, Claude, Cursor, OpenCode, Devin, Antigravity, and Gemini CLI quotas in the Mac menu bar"
  homepage "https://github.com/abdelrahmanmagdii/usage-tracker"

  livecheck do
    url :url
    strategy :github_latest
  end

  depends_on macos: ">= :catalina"

  app "UsageBar.app"

  zap trash: [
    "~/Library/Application Support/com.abdelrahmanamer.usagebar",
    "~/Library/LaunchAgents/UsageBar.plist",
  ]
end
