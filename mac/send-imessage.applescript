-- Send a single item — either a text or a file — to a phone number through the
-- macOS Messages app over iMessage, using the native Messages scripting API.
--
-- Usage:
--   osascript send-imessage.applescript "<phone>" text "<message>"
--   osascript send-imessage.applescript "<phone>" file "<file path>"
--
-- Sending one item per invocation lets the watcher retry the greeting and the
-- image independently, so a retry only re-sends whichever piece failed.
--
-- IMPORTANT — file location: on recent macOS the native `send <file>` only
-- attaches reliably when the file lives in a location Messages is allowed to
-- read (e.g. ~/Pictures). Sending straight off a network share or from
-- arbitrary temp paths silently fails (the text sends, the image doesn't). The
-- watcher therefore stages a JPG copy under ~/Pictures and passes that path
-- here. No GUI scripting / Accessibility permission is needed with this route.
--
-- Requirements:
--   * Messages.app is signed in to an iMessage account.
--   * The app running this (Terminal / the watcher) has Automation permission
--     to control Messages (System Settings → Privacy & Security → Automation).
--   * To reach a non-iPhone (SMS) number, set up Text Message Forwarding on
--     your iPhone for this Mac; otherwise only iMessage-capable numbers work.

on run argv
	if (count of argv) < 3 then error "need: <phone> <text|file> <payload>"
	set targetPhone to item 1 of argv
	set sendKind to item 2 of argv
	set payload to item 3 of argv

	-- Resolve the file reference OUTSIDE the Messages tell block. Inside
	-- `tell application "Messages"` the `file`/`POSIX file` term is shadowed by
	-- Messages' own dictionary, which yields a bad reference and the attachment
	-- silently fails to send (the text still goes through).
	set theFile to missing value
	if sendKind is "file" then set theFile to POSIX file payload

	tell application "Messages"
		set targetService to 1st service whose service type = iMessage
		set targetBuddy to buddy targetPhone of targetService
		if sendKind is "file" then
			send theFile to targetBuddy
		else
			send payload to targetBuddy
		end if
		-- Let the send hand off to Messages before this script exits: an
		-- attachment needs time to attach, and a following send must be spaced
		-- out or Messages drops it.
		delay 2
	end tell
end run
