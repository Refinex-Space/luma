use super::*;
use futures::future::BoxFuture;
use language_model::{
    AuthenticateError, CompactedContext, CompactionResult, LanguageModelClient,
    LanguageModelCompletionStream, LanguageModelProvider, LanguageModelProviderState,
    ProviderCompactionState, ProviderSettingsView,
};

type Request = (LanguageModelRequest, oneshot::Sender<CompactionResult>);

struct NativeProvider {
    fake: Arc<FakeLanguageModelProvider>,
    requests: mpsc::UnboundedSender<Request>,
}

impl LanguageModelProviderState for NativeProvider {
    type ObservableEntity = ();

    fn observable_entity(&self) -> Option<Entity<()>> {
        None
    }
}

impl LanguageModelProvider for NativeProvider {
    fn id(&self) -> LanguageModelProviderId {
        self.fake.id()
    }

    fn name(&self) -> LanguageModelProviderName {
        self.fake.name()
    }

    fn default_model(&self, cx: &App) -> Option<LanguageModel> {
        self.fake.default_model(cx)
    }

    fn default_fast_model(&self, cx: &App) -> Option<LanguageModel> {
        self.fake.default_fast_model(cx)
    }

    fn provided_models(&self, cx: &App) -> Vec<LanguageModel> {
        self.fake.provided_models(cx)
    }

    fn is_authenticated(&self, _: &App) -> bool {
        true
    }

    fn authenticate(&self, _: &mut App) -> Task<Result<(), AuthenticateError>> {
        Task::ready(Ok(()))
    }

    fn settings_view(&self, _: &mut App) -> Option<ProviderSettingsView> {
        None
    }
}

impl LanguageModelClient for NativeProvider {
    fn stream_completion(
        &self,
        model: &LanguageModel,
        request: LanguageModelRequest,
        cx: &AsyncApp,
    ) -> BoxFuture<'static, Result<LanguageModelCompletionStream, LanguageModelCompletionError>>
    {
        self.fake.stream_completion(model, request, cx)
    }

    fn count_input_tokens(
        &self,
        model: &LanguageModel,
        request: LanguageModelRequest,
        cx: &AsyncApp,
    ) -> BoxFuture<'static, Result<Option<u64>, LanguageModelCompletionError>> {
        self.fake.count_input_tokens(model, request, cx)
    }

    fn compact(
        &self,
        _: &LanguageModel,
        request: LanguageModelRequest,
        _: &AsyncApp,
    ) -> BoxFuture<'static, Result<CompactionResult, LanguageModelCompletionError>> {
        let (sender, receiver) = oneshot::channel();
        self.requests
            .unbounded_send((request, sender))
            .expect("receive native request");
        async move {
            receiver
                .await
                .map_err(|_| anyhow!("compaction failed").into())
        }
        .boxed()
    }
}

async fn setup(
    cx: &mut TestAppContext,
) -> (
    Entity<Thread>,
    LanguageModel,
    Arc<FakeLanguageModelProvider>,
    mpsc::UnboundedReceiver<Request>,
) {
    let (thread, _, fake) = setup_thread_for_test(cx).await;
    let (requests, receiver) = mpsc::unbounded();
    let model = fake.update_model("fake", |model| model.supports_explicit_compaction = true);
    cx.update(|cx| {
        LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
            registry.register_provider(
                Arc::new(NativeProvider {
                    fake: fake.clone(),
                    requests,
                }),
                cx,
            );
        });
        thread.update(cx, |thread, cx| {
            thread.set_model(model.clone(), cx);
            thread
                .messages
                .push(user_text_message(ClientUserMessageId::new(), "old user"));
            thread.messages.push(agent_text_message("old assistant"));
        });
    });
    (thread, model, fake, receiver)
}

fn compact(
    thread: &Entity<Thread>,
    cx: &mut TestAppContext,
) -> mpsc::UnboundedReceiver<Result<ThreadEvent>> {
    let events = thread
        .update(cx, |thread, cx| {
            thread.compact(ClientUserMessageId::new(), cx)
        })
        .expect("start manual compaction");
    cx.run_until_parked();
    events
}

fn opaque_context(model: &LanguageModel) -> CompactedContext {
    CompactedContext::ProviderState(ProviderCompactionState::new(
        model.provider_id.clone(),
        "test-format",
        "opaque payload",
    ))
}

#[gpui::test]
async fn below_minimum_uses_summary(cx: &mut TestAppContext) {
    let (thread, _event_stream, fake) = setup_thread_for_test(cx).await;
    let model = fake.update_model("fake", |model| {
        model.supports_explicit_compaction = true;
        model.minimum_explicit_compaction_input_tokens = Some(50_000);
    });
    fake.queue_input_token_count(49_999);
    let _events = thread
        .update(cx, |thread, cx| {
            thread.set_model(model.clone(), cx);
            thread
                .messages
                .push(user_text_message(ClientUserMessageId::new(), "short"));
            thread.compact(ClientUserMessageId::new(), cx)
        })
        .expect("manual compaction should start");
    cx.run_until_parked();
    let counted = fake
        .input_token_count_requests()
        .pop()
        .expect("check native input size");
    assert_eq!(request_texts_after_system(&counted.messages), ["short"]);
    let request = fake
        .pending_completions()
        .pop()
        .expect("use summary fallback");
    assert_eq!(
        request_texts_after_system(&request.messages),
        ["short", COMPACTION_PROMPT]
    );
    finish_compaction(&fake, &model, "summary", cx);
}

#[gpui::test]
async fn opaque_state_survives_reload_and_stays_with_original_model(cx: &mut TestAppContext) {
    let (thread, model, fake, mut requests) = setup(cx).await;
    let _events = compact(&thread, cx);
    let (request, sender) = requests.try_recv().expect("native compaction request");
    assert_eq!(
        request_texts_after_system(&request.messages),
        ["old user", "old assistant"]
    );
    assert!(fake.pending_completions().is_empty());
    let usage = TokenUsage {
        input_tokens: 42,
        output_tokens: 2,
        ..Default::default()
    };
    sender
        .send(CompactionResult {
            context: opaque_context(&model),
            usage,
        })
        .expect("deliver native result");
    cx.run_until_parked();

    let saved = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
    let saved = serde_json::to_vec(&saved).expect("serialize saved thread");
    let restored = cx.update(|cx| {
        let thread = thread.read(cx);
        let project = thread.project.clone();
        let project_context = thread.project_context.clone();
        let registry = thread.context_server_registry.clone();
        let templates = thread.templates.clone();
        cx.new(|cx| {
            Thread::from_db(
                acp_v2::SessionId::new("restored"),
                serde_json::from_slice(&saved).expect("deserialize thread"),
                project,
                project_context,
                registry,
                templates,
                cx,
            )
        })
    });
    restored.update(cx, |thread, cx| {
        assert_eq!(thread.cumulative_token_usage(), usage);
        assert!(!thread.to_markdown().contains("opaque payload"));
        thread
            .messages
            .push(user_text_message(ClientUserMessageId::new(), "new user"));
        let request = thread
            .build_completion_request(CompletionIntent::UserPrompt, cx)
            .expect("follow-up");
        let [_, compacted, new_user] = request.messages.as_slice() else {
            panic!("expected native state and new prompt")
        };
        assert_eq!(
            compacted.content,
            [MessageContent::Compaction(opaque_context(&model))]
        );
        assert_eq!(new_user.string_contents(), "new user");

        let mut other = model.clone();
        other.id = LanguageModelId::from("other".to_owned());
        thread.set_model(other, cx);
        let request = thread
            .build_completion_request(CompletionIntent::UserPrompt, cx)
            .expect("switched model");
        assert_eq!(
            request_texts_after_system(&request.messages),
            ["old user", "old assistant", "new user"]
        );
        assert!(
            !serde_json::to_string(&request)
                .expect("request")
                .contains("opaque payload")
        );
    });
}

#[gpui::test]
async fn cancellation_beats_a_ready_native_response(cx: &mut TestAppContext) {
    let (thread, model, _, mut requests) = setup(cx).await;
    let mut events = compact(&thread, cx);
    let (_, sender) = requests.try_recv().expect("native compaction request");
    let cancellation = thread.update(cx, |thread, cx| thread.cancel(cx));
    sender
        .send(CompactionResult {
            context: opaque_context(&model),
            usage: TokenUsage {
                input_tokens: 42,
                ..Default::default()
            },
        })
        .expect("race the pending cancellation");
    cancellation.await;
    cx.run_until_parked();
    let mut statuses = Vec::new();
    while let Some(event) = events.next().await {
        if let ThreadEvent::ContextCompactionUpdate(update) = event.expect("cancellation succeeds")
        {
            statuses.extend(update.status);
        }
    }
    assert_eq!(statuses, [acp_thread::ContextCompactionStatus::Canceled]);
    thread.read_with(cx, |thread, _| {
        assert_eq!(thread.messages.len(), 2);
        assert_eq!(thread.cumulative_token_usage(), TokenUsage::default());
    });
}

#[gpui::test]
async fn failed_native_request_preserves_original_transcript(cx: &mut TestAppContext) {
    let (thread, _, fake, mut requests) = setup(cx).await;
    let original = thread.update(cx, |thread, _| {
        thread.summary = Some("existing summary".into());
        thread.messages.clone()
    });
    let mut events = compact(&thread, cx);
    let (_, sender) = requests.try_recv().expect("native compaction request");
    drop(sender);
    cx.run_until_parked();
    let mut failed = false;
    while let Some(event) = events.next().await {
        if let Ok(ThreadEvent::ContextCompactionUpdate(update)) = event {
            failed |= update.status == Some(acp_thread::ContextCompactionStatus::Failed);
        }
    }
    assert!(failed);
    assert!(fake.pending_completions().is_empty());
    thread.read_with(cx, |thread, _| {
        assert_eq!(thread.messages, original);
        assert_eq!(thread.summary.as_deref(), Some("existing summary"));
    });
}

#[gpui::test]
async fn automatic_summary_replays_only_readable_text_to_another_provider(cx: &mut TestAppContext) {
    let (thread, mut model, fake, mut requests) = setup(cx).await;
    model.minimum_explicit_compaction_input_tokens = Some(50_000);
    model.upstream_provider_id = Some(LanguageModelProviderId::new("upstream"));
    fake.queue_input_token_count(50_000);
    let _events = thread
        .update(cx, |thread, cx| {
            thread.set_model(model.clone(), cx);
            thread.context_usage = Some(TokenUsage {
                input_tokens: 960_000,
                ..Default::default()
            });
            thread.send(ClientUserMessageId::new(), vec!["new user"], cx)
        })
        .expect("start turn");
    cx.run_until_parked();
    let (request, sender) = requests
        .try_recv()
        .expect("native request at minimum input");
    assert_eq!(
        request_texts_after_system(&request.messages),
        ["old user", "old assistant"]
    );
    assert_eq!(fake.input_token_count_requests(), [request]);
    let context = CompactedContext::Summary {
        content: "readable summary".into(),
        provider_state: Some(ProviderCompactionState::new(
            model.upstream_provider_id(),
            "test-format",
            "opaque payload",
        )),
    };
    sender
        .send(CompactionResult {
            context: context.clone(),
            usage: TokenUsage::default(),
        })
        .expect("deliver summary");
    cx.run_until_parked();
    let request = fake.pending_completions().pop().expect("follow-up");
    let [_, compacted, new_user] = request.messages.as_slice() else {
        panic!("expected native summary and unanswered prompt")
    };
    assert_eq!(compacted.role, Role::Assistant);
    assert_eq!(compacted.content, [MessageContent::Compaction(context)]);
    assert_eq!(new_user.string_contents(), "new user");
    fake.end_stream(&model, &request);
    cx.run_until_parked();

    let events = thread.update(cx, |thread, cx| {
        let mut other = model.clone();
        other.provider_id = LanguageModelProviderId::new("other");
        thread.set_model(other, cx);
        let request = thread
            .build_completion_request(CompletionIntent::UserPrompt, cx)
            .expect("switched provider");
        assert_eq!(
            request_texts_after_system(&request.messages),
            vec![
                "old user".to_owned(),
                summary_request_text("readable summary"),
                "new user".to_owned()
            ]
        );
        assert!(
            !serde_json::to_string(&request)
                .expect("request")
                .contains("opaque payload")
        );
        assert!(!thread.to_markdown().contains("opaque payload"));
        thread.replay(cx)
    });
    let replay = events.collect::<Vec<_>>().await;
    assert!(replay.iter().any(|event| matches!(
        event, Ok(ThreadEvent::ContextCompactionUpdate(update))
            if update.summary_delta == "readable summary"
    )));
}

#[gpui::test]
async fn invalid_context_never_replaces_history(cx: &mut TestAppContext) {
    let (thread, _, _, mut requests) = setup(cx).await;
    let original = thread.read_with(cx, |thread, _| thread.messages.clone());
    for context in [
        CompactedContext::ProviderState(ProviderCompactionState::new(
            LanguageModelProviderId::new("foreign"),
            "test-format",
            "other backend",
        )),
        CompactedContext::Summary {
            content: " ".into(),
            provider_state: None,
        },
    ] {
        let events = compact(&thread, cx);
        let (_, sender) = requests.try_recv().expect("native compaction request");
        sender
            .send(CompactionResult {
                context,
                usage: TokenUsage::default(),
            })
            .expect("deliver invalid context");
        cx.run_until_parked();
        assert!(events.collect::<Vec<_>>().await.iter().any(Result::is_err));
        thread.read_with(cx, |thread, _| assert_eq!(thread.messages, original));
    }
}

#[gpui::test]
async fn secondary_summarizer_gets_last_readable_summary_and_no_opaque_state(
    cx: &mut TestAppContext,
) {
    let (thread, model, fake, mut requests) = setup(cx).await;
    thread.update(cx, |thread, _| {
        thread.messages.push(summary_compaction("previous summary"));
        thread
            .messages
            .push(user_text_message(ClientUserMessageId::new(), "recent turn"));
    });
    let _events = compact(&thread, cx);
    let (_, sender) = requests.try_recv().expect("native compaction request");
    sender
        .send(CompactionResult {
            context: opaque_context(&model),
            usage: TokenUsage::default(),
        })
        .expect("deliver native result");
    cx.run_until_parked();
    let secondary = fake.update_model("secondary", |model| {
        model.supports_explicit_compaction = true
    });
    thread.update(cx, |thread, cx| {
        thread
            .messages
            .push(user_text_message(ClientUserMessageId::new(), "new user"));
        set_registry_compaction_model(cx, Some(secondary.clone()));
    });
    let _events = compact(&thread, cx);
    let request = fake
        .pending_completions_for(&secondary)
        .pop()
        .expect("portable summary request");
    assert_eq!(
        request_texts_after_system(&request.messages),
        [
            "old user".to_owned(),
            summary_request_text("previous summary"),
            "recent turn".to_owned(),
            "new user".to_owned(),
            COMPACTION_PROMPT.to_owned(),
        ]
    );
    assert!(
        !serde_json::to_string(&request)
            .expect("request")
            .contains("opaque payload")
    );
    finish_compaction(&fake, &secondary, "summary", cx);
}
