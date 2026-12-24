---
title: GitHub and Zed accounts
description: "Browse GitHub repositories and manage optional Zed services in Luma."
---

# Accounts in Luma

Local editing works without signing in. GitHub repository browsing and Zed services have separate sessions. Signing out of one leaves the other connected. Settings and installed extensions stay on this device.

## GitHub repositories

Open the gear menu in the upper-right corner of the title bar and select **Sign In with GitHub**. If you're already connected, select **GitHub Repositories** to browse repositories or sign out.

- **Sign In with GitHub** appears in builds configured with a Luma GitHub App. Enter the displayed device code at [github.com/login/device](https://github.com/login/device). Check the app name and permissions before authorizing. Close the dialog to cancel a pending authorization. Luma uses the system keychain for the session and checks for a saved login when you open the dialog. Sign in again if the session expires.
- **Connect GitHub CLI** uses your current github.com account for this Luma session. If needed, install [GitHub CLI](https://cli.github.com/) and run `gh auth login` in a terminal first. Disconnecting in Luma leaves the CLI signed in. The CLI may have broader permissions than Luma uses.

Luma requests your profile and lists accessible repositories in pages of 20. Select a repository to open it on GitHub. Private repository visibility depends on your access and, for device authorization, the repositories available to the GitHub App. Signing out removes the local login. To revoke the app authorization, use GitHub's application settings.

For a custom build, register a [GitHub App with device flow enabled](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-a-user-access-token-for-a-github-app#using-the-device-flow-to-generate-a-user-access-token). Use only read access to [repository metadata](https://docs.github.com/en/rest/repos/repos#list-repositories-for-the-authenticated-user). Set `LUMA_GITHUB_CLIENT_ID` to the app's public client ID when compiling Luma. Keep secrets and private keys out of the build.

## Zed services

Use **Settings → AI → General → Zed Account** for sign-in, organization selection, subscription management and sign-out. This account provides access to real-time [collaboration](./collaboration/overview.md) and Zed-hosted models. You can also [configure your own model provider](./ai/use-api-access.md) without a Zed account.

Luma stores the Zed session separately in the system keychain. It checks for a saved session at startup only after a successful sign-in for this Luma data directory and server. The local marker contains no credentials. If the session is missing or expired, Luma stays signed out without opening a browser.

When upgrading from a version that shared the Zed keychain entry, sign in again if you use Zed services. Luma leaves the original entry untouched. Signing out in Luma clears its own saved session and stops automatic restoration.

## Signing In

Zed uses GitHub's OAuth flow to authenticate users, requiring only the `read:user` GitHub scope, which grants read-only access to your GitHub profile information.

1. Open **Settings → AI → General** or run {#action client::SignIn} from the command palette to open this page. Click **Sign In to Zed** to start authorization.
2. Your default web browser will open to the Zed sign-in page.
3. Authenticate with your GitHub account when prompted.
4. After successful authentication, your browser will display a confirmation, and you'll be automatically signed in to Zed.

**Note**: If you're behind a corporate firewall, ensure that connections to `zed.dev` and `collab.zed.dev` are allowed.

## Signing Out

To sign out of Zed, you can use either of these methods:

- Open **Settings → AI → General** and select **Sign Out of Zed**.
- Open the command palette and run the {#action client::SignOut} command.

## Email Addresses {#email}

Your Zed account's email address is the address provided by GitHub OAuth. If you have a public email address then it will be used, otherwise your primary GitHub email address will be used. Changes to your email address on GitHub can be synced to your Zed account by [signing in to zed.dev](https://zed.dev/sign_in).

Stripe is used for billing, and will use your Zed account's email address when starting a subscription. Changes to your Zed account email address do not currently update the email address used in Stripe. See [Updating Billing Information](./account/billing.md#updating-billing-info) for how to change this email address.

## Hiding GitHub sign-in

Set `title_bar.show_sign_in` to `false` to hide **Sign In with GitHub** in the gear menu. You can still open **GitHub Repositories** while signed in. See [Visual Customization](./visual-customization.md).
