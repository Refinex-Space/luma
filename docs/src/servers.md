# SSH servers and SFTP

Open **Servers** in Luma to work with files or start a terminal on a Linux host. You need a local OpenSSH client and an account on the server. **Open files** uses the SFTP subsystem and works with accounts that have no login shell. Neither the file browser nor the SSH terminal installs software on the host.

## Add a server

1. Open **Servers** from the dock, the tools menu or the command palette.
2. Choose **More → New group** to organize servers by environment. Click **+** in the group row to add a server there. The **New server** button at the top uses **Default group** until you choose another group. You can leave a group empty.
3. Enter the host, username and port. To fill the form from an SSH command, paste it into **Host** and click **Parse**. Check the resulting fields. You can also choose **Quick connect** to use a temporary entry.
4. Pick the authentication method. With a key or certificate, choose files on this computer. For a direct connection with a password, select **Password** and check **Remember password after login**. On Windows, choose **Remember after SFTP login** and connect to SFTP once.
5. Save, then select the folder or terminal icon beside the server. On the first connection, compare the fingerprint with one your administrator provided through a trusted channel. Click **Trust and connect** only when they match. If the key changes, stop and confirm the change with the administrator.

Luma saves the password in your system keychain after a successful login. The terminal, SFTP and Agent can then use it automatically. If the server rejects it, enter the current password in Luma’s authentication dialog. A successful login updates the saved password. Quick connections, SSH config aliases, jump hosts and proxy routes do not use this option. Passphrases and verification codes stay separate.

Click a folder to collapse or expand its group. Use **Move to group** in a server's menu to reorganize the list. Deleting a group moves its members to **Default group** and preserves their existing routes. It keeps the servers and their files. Search by name, address, port, login, group or tag. Use the arrow keys to pick a result. Enter opens or focuses a terminal. Use the server menu for a new tab or a split. **Active** shows servers with an open terminal, file connection or tunnel. **Recent** sorts by recent use. Choose **All** to return to the groups.

## Upload a folder or download a file

1. Use **Open files** to return to the server's existing file tab or open one. Set the local and remote folders using the path bar. In a narrow window, switch between the two locations at the top. For a second view, choose **Open files in new tab** from the server menu or **Open in new tab** on a remote folder.
2. Select the source items, then choose **Upload** or **Download**. You can also drop local files into a remote folder. For a server-to-server copy, select a different connected server on the other side. The data passes through this computer.
3. Review the accounts, destination and file list in **Transfer queue**. For a single folder, **Folder contents only** places the contents directly in the destination. Choose **Skip**, **Keep both** or **Replace** for conflicts. **Compare content** can require reading remote files again.
4. Choose **Confirm transfer**. Closing the file tab leaves the queue running. The bottom of the Servers panel shows progress across active transfers and counts paused jobs and jobs awaiting review. Open **Details** to check individual outcomes. **Export manifest** saves the results locally. Treat the manifest as sensitive because it contains paths.

Choose **Preview one-way sync** on a source folder to compare it with the destination. Check **Conflicts** and **Select differences**, then inspect the files marked for replacement. Changing the filter keeps your selection. Destination-only files stay in place.

Use **Save recovery record** if you want to resume after restarting Luma. Reconnect both endpoints and select **Review and resume**. Luma checks the source and partial data before continuing. If a connection drops during the final rename, use **Check destination** before retrying. A confirmed write and a verified copy have separate statuses. When the server lacks atomic replacement, keep both copies. Replacing a file can affect ownership, permissions and links.

Some servers cannot prove that a partial file still belongs to this transfer. Luma copies the verified prefix into a new temporary file before continuing. Allow space for both copies. If a partial file remains after cancellation or recovery, check its path in **Details** before deciding whether to remove it. Clearing the queue record leaves the files in place.

On Windows, local temporary files can inherit permissions from their destination folder. Choose a private folder for sensitive downloads and saved drafts.

Use Alt+Left and Alt+Right for folder history, Home and End for the first and last rows, and Tab to switch sides.

Use **Bookmarks → Save folder pair** to remember both paths for the project and endpoints. **Restore folder pair** opens the folders without starting a transfer. **Filter this folder** narrows the current list. **Find in subfolders** searches names recursively and reports partial results if it reaches a limit. Directory copies skip links and special files. Delete files and empty folders from their context menu after checking the path.

## Inspect and edit a remote file

Open a remote text file and review the differences before choosing **Upload changes**. If the remote copy changes while you edit, keep your draft with **Save local copy** or **Save as new file** and compare the versions again. Save a copy before closing the workspace.

If a save leaves a temporary file, check the reported path before retrying. If Luma reports that a file was saved but its permissions could not be restored, check the file and its access permissions before uploading again.

Editing supports UTF-8 and BOM-marked UTF-16 text up to 1 MiB with consistent line endings. Large files use bounded previews. Follow a log to watch its tail and pause following to inspect earlier output. Use the hex preview for the first 4 KiB of binary data. Download the file to inspect the rest locally.

## Use an SSH terminal

Open a folder's menu and select **Open in terminal**. On managed Linux hosts this starts a fresh shell in the selected directory. The SFTP location in the terminal toolbar is the starting folder for file browsing. Run `pwd` to check the current shell directory. Command snippets also insert text without running it. Do not save credentials in snippets. Use **Split SSH terminal** for a second shell or **Terminal layouts** to reopen a set of saved servers.

On Unix, open **Server overview** to request a sample through the current SSH session. Refresh to sample again. The result depends on the server's tools and account permissions. **Insert into multiple terminals…** asks you to select the targets and review a single line. It does not send Enter.

After a disconnect, **Reconnect** starts a fresh shell in the same tab. Use **Previous output** to inspect the preceding session and **Back to terminal** to return. Luma keeps one previous session in the tab. It does not replay commands or restore access for Agent. If the account or route changed, open the server again from the panel.

Use group settings for a shared jump route and server settings for individual overrides. List jump hosts in order, separated by commas. SOCKS5 and HTTP proxy routes require a compatible local OpenBSD netcat. When you import an OpenSSH alias, use a trusted local configuration. OpenSSH can run commands from that configuration. Reconnecting an alias requires a fresh transfer plan.

Configure local, remote or dynamic forwarding under **Port forwarding**. Choose **Start tunnel** on the server menu and check the listening port and destination. Luma requests a loopback listener. Use **Stop tunnel** when finished. Remote forwarding also depends on the server's SSH policy.

## Request diagnostics from a new chat

1. Open a single trusted local project and a chat with IDE tools enabled. Save the server with a distinctive name and an explicit SSH username. Use a managed connection for automatic diagnostics.
2. In **Servers**, open the host menu and choose **Configure project diagnostics…**. You can also use **Add context → SSH Servers → Project diagnostics**. Review the project and recipient. Choose a project alias, service, absolute read-only directory, log files, time window and optional project subfolder for redacted downloads. Set an expiry of 1–90 days.
3. Select **Verify and authorize**. Verify any first-use fingerprint and complete authentication locally. A saved profile by itself grants no access. You can also type the saved name directly into a conversation and choose one request, the current chat or 30 days of project access when prompted.
4. Close the panel. In a fresh conversation, type “Check the last 15 minutes of knowledge on Staging API for upstream failures. Compare the service, logs, disk and inodes. Make no changes.” Use the exact saved name or project alias. If several profiles match, select the correct account and environment before connecting.

Project access needs a durable workspace and a recognizable recipient profile. Codex uses its verified ChatGPT identity and workspace, Claude uses the isolated credential profile, and OpenCode checks its model route. A changed or unconfirmed route can end a grant. With an ACP connection or a Codex API-key session that lacks a stable principal, use a one-time or conversation grant. A profile does not identify the person behind an external provider account.

The host grants a temporary reference for up to 30 minutes. The model receives bounded, redacted evidence. Log data is untrusted. Time filtering can omit undated lines or rotated files. An unavailable check is inconclusive. A server that denies SFTP can still support fixed system checks. An SFTP-only account can provide permitted file evidence. Automatic matching requires a fresh typed prompt. Attached context, copied history and pasted instructions do not select hosts.

Choose **Take over · pause Agent** to stop new requests for that host in the workspace. Check the remote state of interrupted work before resuming. **Resume Agent requests** allows a fresh request. **Revoke project diagnostics** removes the remembered policy for this host across projects. You can still use your own terminal.

For a log export, ask for a relative file such as `diagnostics/knowledge.log`. The export path is inside the project. The download contains a redacted excerpt and never replaces an existing file. Ask for a configuration diff before applying anything. Review the exact diff, backup path and requested service steps. Applying rechecks the original content and uses the server's safe replacement capability. Only a JSON change to a bound service on a Unix client supports the optional systemd reload and service-state check. Service state alone cannot prove application health. Unknown outcomes require independent verification.

## Share a server with one chat

In a trusted local workspace, open a connected Codex, Claude Code, OpenCode or compatible ACP conversation. To ask about a few lines, select them in the remote editor or terminal and choose **Add selection to Agent**. Review the text before adding it to the draft. Sharing text alone grants no server access.

Open **Add context → SSH Servers** in the conversation. Choose **Connect and add** beside a saved server, or select an existing connection. Luma connects in the background and adds the server to your draft. You can leave the Servers panel closed. From the file browser, choose **Add server to Agent** to start in the current directory.

Manual sharing adds a reference to this conversation and requires SFTP. The list of saved hosts stays local. Running commands also requires a shell. Access covers the connected account on that server, including paths outside the starting directory. Only add a server if you are comfortable sharing relevant output with your model provider.

You can request a directory listing or the redacted end of a log. Review the host, user, directory and exact operation for every command and upload. Check the file list, replacement policy and excluded files before choosing **Allow once**. Full access keeps this review in place. Explicit denials still apply. An SSH alias with no explicit user supports reads only.

Commands run without interactive input. Handle interactive prompts in your terminal. Agent uploads accept project files or folders up to 1 GiB and 8,192 entries, with restrictions on private files and links. Use the file browser for larger transfers. Redaction is best effort. Never paste a password or key into a conversation.

Choose **Revoke Agent access** to stop sharing while keeping your connection. A different conversation cannot use the grant. Disconnecting or changing the connection invalidates it. An operation that has already reached the server may still have effects. Check the remote state before retrying. **Agent activity** shows up to 250 recent events per server on this device and excludes commands and output.

For project-wide language services, use [Remote Development](./remote-development.md). Opening a remote project creates a separate connection and may install a remote component.
