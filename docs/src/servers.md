# SSH servers and SFTP

Open **Servers** in Luma to work with files or start a terminal on a Linux host. You need a local OpenSSH client and an account on the server. **Open files** uses the SFTP subsystem and works with accounts that have no login shell. Neither the file browser nor the SSH terminal installs software on the host.

## Add a server

1. Open **Servers** from the dock, the tools menu or the command palette.
2. Choose **New group** to organize servers by environment. Click **+** in the group row to add a server there. The **New server** button at the top uses **Default group** until you choose another group. You can leave a group empty.
3. Enter the host, username and port. To fill the form from an SSH command, paste it into **Host** and click **Parse**. Check the resulting fields. You can also choose **Quick connect** to use a temporary entry.
4. Pick the authentication method. With a key or certificate, choose files on this computer. For a direct connection with a password, select **Password** and check **Remember password after login**. On Windows, choose **Remember after SFTP login** and connect to SFTP once.
5. Save, then select the folder or terminal icon beside the server. On the first connection, compare the fingerprint with one your administrator provided through a trusted channel. Click **Trust and connect** only when they match. If the key changes, stop and confirm the change with the administrator.

Luma saves the password in your system keychain after a successful login. The terminal, SFTP and Agent can then use it automatically. If the server rejects it, enter the current password in Luma’s authentication dialog. A successful login updates the saved password. Quick connections, SSH config aliases, jump hosts and proxy routes do not use this option. Passphrases and verification codes stay separate.

Click a folder to collapse or expand its group. Use **Move to group** in a server's menu to reorganize the list. Deleting a group moves its members to **Default group** and preserves their existing routes. It keeps the servers and their files. Search by name, address, group or tag. **Active** shows servers with an open terminal, file connection or tunnel. **Recent** sorts by recent use. Choose **All** to return to the groups.

## Upload a folder or download a file

1. Use **Open files** to return to the server's existing file tab or open one. Set the local and remote folders using the path bar. In a narrow window, switch between the two locations at the top. For a second view, choose **Open files in new tab** from the server menu or **Open in new tab** on a remote folder.
2. Select the source items, then choose **Upload** or **Download**. You can also drop local files into a remote folder. For a server-to-server copy, select a different connected server on the other side. The data passes through this computer.
3. Review the accounts, destination and file list in **Transfer queue**. For a single folder, **Folder contents only** places the contents directly in the destination. Choose **Skip**, **Keep both** or **Replace** for conflicts. **Compare content** can require reading remote files again.
4. Choose **Confirm transfer**. Closing the file tab leaves the queue running. The bottom of the Servers panel shows progress across active transfers and counts paused jobs and jobs awaiting review. Open **Details** to check individual outcomes. **Export manifest** saves the results locally. Treat the manifest as sensitive because it contains paths.

Use **Save recovery record** if you want to resume after restarting Luma. Reconnect both endpoints and select **Review and resume**. Luma checks the source and partial data before continuing. If a connection drops during the final rename, use **Check destination** before retrying. A confirmed write and a verified copy have separate statuses. When the server lacks atomic replacement, keep both copies. Replacing a file can affect ownership, permissions and links.

Some servers cannot prove that a partial file still belongs to this transfer. Luma copies the verified prefix into a new temporary file before continuing. Allow space for both copies. If a partial file remains after cancellation or recovery, check its path in **Details** before deciding whether to remove it. Clearing the queue record leaves the files in place.

On Windows, local temporary files can inherit permissions from their destination folder. Choose a private folder for sensitive downloads and saved drafts.

Use Alt+Left and Alt+Right for folder history, Home and End for the first and last rows, and Tab to switch sides.

Use **Bookmarks → Save folder pair** to remember both paths for the project and endpoints. **Restore folder pair** opens the folders without starting a transfer. **Filter this folder** narrows the current list. **Find in subfolders** searches names recursively and reports partial results if it reaches a limit. Directory copies skip links and special files. Delete files and empty folders from their context menu after checking the path.

## Inspect and edit a remote file

Open a remote text file and review the differences before choosing **Upload changes**. If the remote copy changes while you edit, keep your draft with **Save local copy** or **Save as new file** and compare the versions again. Save a copy before closing the workspace.

If a save leaves a temporary file, check the reported path before retrying. If Luma reports that a file was saved but its permissions could not be restored, check the file and its access permissions before uploading again.

Editing supports UTF-8 text up to 1 MiB with consistent line endings. Large files use bounded previews. Follow a log to watch its tail and pause following to inspect earlier output. For binary files or larger images, download the file to inspect it locally.

## Use an SSH terminal

Open a folder's menu and select **Open in terminal**. **Insert cd** prepares the directory change for you to review. Press Enter to run it. Command snippets also insert text without running it. Do not save credentials in snippets. Use **Split SSH terminal** for a second shell or **Terminal layouts** to reopen a set of saved servers.

After a disconnect, **Reconnect** starts a fresh shell in the same tab. Use **Previous output** to inspect the preceding session and **Back to terminal** to return. Luma keeps one previous session in the tab. It does not replay commands or restore access for Agent. If the account or route changed, open the server again from the panel.

Use group settings for a shared jump route and server settings for individual overrides. List jump hosts in order, separated by commas. SOCKS5 and HTTP proxy routes require a compatible local OpenBSD netcat. When you import an OpenSSH alias, use a trusted local configuration. OpenSSH can run commands from that configuration. Reconnecting an alias requires a fresh transfer plan.

Configure local, remote or dynamic forwarding under **Port forwarding**. Choose **Start tunnel** on the server menu and check the listening port and destination. Luma requests a loopback listener. Use **Stop tunnel** when finished. Remote forwarding also depends on the server's SSH policy.

## Work with Luma Agent

In a trusted local workspace, start a built-in Agent conversation with the SSH tool enabled. To ask about a few lines, select them in the remote editor or terminal and choose **Add selection to Agent**. Review the text before adding it to the draft. Sharing text alone grants no server access.

Open **Add context → SSH Servers** in the conversation. Choose **Connect and add** beside a saved server, or select an existing connection. Luma connects in the background and adds the server to your draft. You can leave the Servers panel closed. From the file browser, choose **Add server to Agent** to start in the current directory.

Agent only sees servers you add to this conversation. Adding a server requires SFTP. Running commands also requires a shell. Access covers the connected account on that server, including paths outside the starting directory. Only add a server if you are comfortable sharing relevant output with your model provider.

For example, ask Agent to check disk usage, diagnose a failing container or upload the project's build directory and prepare a deployment. Recognized routine checks can run immediately. Deletions, privilege changes, installation, service changes, risky uploads and commands that cannot be classified as routine require a separate review. Check the target, directory and entire operation before choosing **Allow once**. Full access keeps this review in place. Explicit denials still apply.

Commands run without interactive input. Handle interactive prompts in your terminal. Agent uploads accept project files or folders up to 1 GiB and 8,192 entries, with restrictions on private files and links. Use the file browser for larger transfers. Redaction is best effort. Never paste a password or key into a conversation.

Choose **Revoke Agent access** to stop sharing while keeping your connection. Disconnecting or changing the active conversation also invalidates the grant. An operation that has already reached the server may still have effects. Check the remote state before retrying. **Agent activity** shows up to 250 recent events per server on this device and excludes commands and output.

For project-wide language services, use [Remote Development](./remote-development.md). Opening a remote project creates a separate connection and may install a remote component.
