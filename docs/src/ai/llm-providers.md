---
title: LLM Providers in Luma
description: Configure an IDE model provider for prompt enhancement, summaries and Git assistance.
---

# LLM Providers

Open {#action agent::OpenSettings}, then choose **AI Assistance → LLM Providers**. Configure a provider and select the [model for each feature](./agent-settings.md#feature-specific-models). The IDE starts without a default model.

You can use these features without an agent connection. Each [chat or terminal session](./agents.md) has its own account, model selection and tools. Signing in to that agent doesn't authorize a separate request from the IDE.

## Choose a Model Access Path {#choose-a-model-access-path}

| Model access path                                                 | Best when                                                             | Source of truth                       |
| ----------------------------------------------------------------- | --------------------------------------------------------------------- | ------------------------------------- |
| [Use Zed-Hosted Models](../account/zed-hosted-models.md)          | You want models billed through Zed                                    | Account & Billing > Zed-Hosted Models |
| [Use API Access](./use-api-access.md)                             | You have provider API access, credits, or usage billing               | Use API Access                        |
| [Use an Existing Subscription](./use-an-existing-subscription.md) | You already pay for ChatGPT, Claude, Copilot, or another subscription | Use an Existing Subscription          |
| [Use a Gateway](./use-a-gateway.md)                               | You route through OpenRouter, Bedrock, Vercel, or a similar platform  | Use a Gateway                         |
| [Use a Local Model](./use-a-local-model.md)                       | You run models locally or self-hosted                                 | Use a Local Model                     |

Use the setup pages for provider-specific instructions. To work with an agent's own tools and history, see [Agents](./agents.md).

## Edit Prediction {#edit-prediction}

[Edit Prediction](./edit-prediction.md) has its own provider setup under `edit_predictions`. Use [Composer Predictions](./agent-panel.md#composer-predictions) for a suggested follow-up in a chat. It has separate controls.

## Anthropic-Compatible Providers {#anthropic-api-compatible}

Anthropic-compatible provider setup has moved to [Use API Access](./use-api-access.md#anthropic-compatible).

## OpenAI-Compatible Providers {#openai-api-compatible}

OpenAI-compatible provider setup has moved to [Use API Access](./use-api-access.md#openai-compatible).
