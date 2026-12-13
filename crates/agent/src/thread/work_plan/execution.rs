use super::*;
use crate::{NativeAgentConnection, NativeThreadEnvironment};
use acp_thread::AcpThread;

impl Thread {
    pub fn plan_budget_exhausted(&self) -> bool {
        self.work_plan().is_some_and(|plan| {
            plan.phase != WorkPhase::Planning
                && plan.exhausted(self.cumulative_token_usage.total_tokens())
        })
    }

    pub fn can_delegate_plan(&self, cx: &App) -> bool {
        let settings = AgentSettings::get_global(cx);
        let name = SpawnAgentTool::NAME;
        !self.is_subagent()
            && !TrustedWorktrees::has_restricted_worktrees(
                &self.project.read(cx).worktree_store(),
                cx,
            )
            && settings
                .profiles
                .get(&self.profile_id)
                .is_some_and(|profile| profile.is_tool_enabled(name))
            && self
                .tools
                .get(name)
                .zip(self.model())
                .is_some_and(|(tool, model)| tool.supports_provider(&model.provider_id()))
            && crate::tools::tool_feature_flag_enabled(name, cx)
            && self.work_plan().is_some_and(|plan| {
                !matches!(
                    decide_permission_from_settings(name, &plan.steps, settings),
                    ToolPermissionDecision::Deny(_)
                )
            })
    }

    pub(in crate::thread) fn charge_goal_request(&mut self, cx: &mut Context<Self>) -> Result<()> {
        let Some(plan) = &mut self.work_plan else {
            return Ok(());
        };
        let Some(worker) = &mut plan.worker else {
            return Ok(());
        };
        anyhow::ensure!(
            plan.phase == WorkPhase::Running && worker.prompt.is_none(),
            "{}",
            ui::t("Paused")
        );
        let tokens = self.cumulative_token_usage.total_tokens();
        worker.parent.update(cx, |parent, cx| {
            anyhow::ensure!(
                parent.can_delegate_plan(cx) && parent.profile_id == self.profile_id,
                "{}",
                ui::t("Subagents unavailable for this plan")
            );
            let plan = parent
                .work_plan
                .as_mut()
                .filter(|plan| plan.active(worker.index, &worker.batch, &self.id.0))
                .context("Stale plan worker")?;
            plan.worker_tokens = plan
                .worker_tokens
                .saturating_add(tokens.saturating_sub(worker.charged_tokens));
            worker.charged_tokens = tokens;
            cx.notify();
            anyhow::ensure!(
                !plan.exhausted(parent.cumulative_token_usage.total_tokens()),
                "{}",
                ui::t("Goal budget reached. Review progress before resuming.")
            );
            plan.requests += 1;
            Ok(())
        })?
    }
}

struct Assignment {
    index: usize,
    handle: Rc<dyn SubagentHandle>,
    thread: Entity<Thread>,
    prompt: String,
}

impl Assignment {
    fn start(
        self,
        parent: &Entity<Thread>,
        batch: &str,
        cx: &mut AsyncApp,
    ) -> Task<(usize, String, WorkStepState, u64)> {
        let Self {
            index,
            handle,
            thread,
            prompt,
        } = self;
        let session = handle.id().to_string();
        let timeout = thread.update(cx, |child, cx| {
            let mut plan = WorkPlan::new(false);
            plan.phase = WorkPhase::Running;
            plan.started_at = parent
                .read(cx)
                .work_plan()
                .map_or_else(Utc::now, |plan| plan.started_at);
            plan.worker = Some(Worker {
                parent: parent.downgrade(),
                batch: batch.to_owned(),
                index,
                prompt: Some(prompt.clone()),
                charged_tokens: 0,
            });
            let deadline = plan.started_at + chrono::Duration::minutes(WorkPlan::MINUTES);
            child.work_plan = Some(plan);
            cx.background_executor()
                .timer((deadline - Utc::now()).to_std().unwrap_or_default())
        });
        let mut send = handle.send(prompt, cx).fuse();
        cx.spawn(async move |cx| {
            let state = futures::select_biased! {
                result = send => {
                    if result.is_ok() {
                        WorkStepState::Review
                    } else {
                        thread.read_with(cx, |child, _| Self::failed_state(child))
                    }
                },
                _ = timeout.fuse() => {
                    thread.update(cx, |child, cx| child.request_cancel(cx)).detach();
                    if send.await.is_err() {
                        log::debug!("Plan worker stopped at its time limit");
                    }
                    WorkStepState::Unknown
                }
            };
            let outstanding = thread.update(cx, |child, cx| {
                child.stop_running_terminals(cx);
                let tokens = child.cumulative_token_usage.total_tokens();
                let Some(plan) = &mut child.work_plan else {
                    return 0;
                };
                plan.phase = WorkPhase::Review;
                let charged = plan.worker.take().map_or(0, |worker| worker.charged_tokens);
                cx.notify();
                tokens.saturating_sub(charged)
            });
            (index, session, state, outstanding)
        })
    }

    fn failed_state(thread: &Thread) -> WorkStepState {
        // A failed model request can follow successful writes. A tool request alone
        // is enough to require reconciliation, even if the result was never received.
        if thread
            .messages
            .iter()
            .filter_map(|message| message.as_agent_message())
            .any(|message| {
                message
                    .content
                    .iter()
                    .any(|content| matches!(content, AgentMessageContent::ToolUse(_)))
            })
        {
            WorkStepState::Unknown
        } else {
            WorkStepState::Failed
        }
    }
}

impl NativeAgentConnection {
    pub fn execute_plan_batch(
        &self,
        session: &Entity<AcpThread>,
        expected: &WorkPlan,
        renew_budget: bool,
        cx: &mut App,
    ) -> Result<Task<Result<()>>> {
        let id = session.read(cx).session_id().clone();
        let parent = self.thread(&id, cx).context("Plan session closed")?;
        let thread = parent.read(cx);
        let ready = expected.ready_steps();
        anyhow::ensure!(
            thread.can_change_plan()
                && thread.work_plan() == Some(expected)
                && !ready.is_empty()
                && session.read(cx).status() == acp_thread::ThreadStatus::Idle
                && !session.read(cx).has_unsettled_submissions()
                && !session.read(cx).is_waiting_for_confirmation()
                && self
                    .0
                    .read(cx)
                    .sessions
                    .get(&id)
                    .is_some_and(|current| current.acp_thread == *session),
            "{}",
            ui::t("Plan changed. Review it again.")
        );
        anyhow::ensure!(
            renew_budget || !thread.plan_budget_exhausted(),
            "{}",
            ui::t("Goal budget reached. Review progress before resuming.")
        );
        anyhow::ensure!(
            thread.can_delegate_plan(cx),
            "{}",
            ui::t("Subagents unavailable for this plan")
        );
        let model = thread.model().cloned().context("No model selected")?;
        let profile = thread.profile_id.clone();
        let environment = NativeThreadEnvironment {
            agent: self.0.downgrade(),
            thread: parent.downgrade(),
            acp_thread: session.downgrade(),
        };
        let mut assignments = Vec::new();
        for index in ready {
            let title = expected.steps.get(index).context("Missing plan step")?;
            let task = expected.remaining(index).unwrap_or(title);
            let prompt = format!(
                "Work only on step {}. Inspect existing changes first. Do not repeat completed actions. Respect all tool permissions. Report evidence and any unfinished work.\n\nGoal for context only: {}\n\nAssigned work: {}",
                index + 1,
                expected.objective,
                task
            );
            anyhow::ensure!(
                !matches!(
                    decide_permission_from_settings(
                        SpawnAgentTool::NAME,
                        std::slice::from_ref(&prompt),
                        AgentSettings::get_global(cx)
                    ),
                    ToolPermissionDecision::Deny(_)
                ),
                "{}",
                ui::t("Subagents unavailable for this plan")
            );
            let handle =
                environment.create_subagent_thread(format!("{}. {title}", index + 1), None, cx)?;
            let thread = self
                .thread(&handle.id(), cx)
                .context("Missing plan worker")?;
            thread.update(cx, |child, cx| {
                child.inherit_parent_settings(&parent, cx);
                child.inherits_parent_model_settings = true;
                child.set_model(model.clone(), cx);
                child.tools.remove(CreateThreadTool::NAME);
                // Registration makes the child visible before the parent checkpoint has finished.
                child.work_plan = Some(WorkPlan::new(false));
            });
            assignments.push(Assignment {
                index,
                handle,
                thread,
                prompt,
            });
        }
        let workers = assignments
            .iter()
            .map(|worker| (worker.index, worker.handle.id().to_string()))
            .collect::<Vec<_>>();
        let batch = parent
            .update(cx, |parent, cx| {
                let tokens = parent.cumulative_token_usage.total_tokens();
                let batch =
                    parent
                        .work_plan
                        .as_mut()?
                        .begin_batch(&workers, tokens, renew_budget)?;
                cx.notify();
                Some(batch)
            })
            .context("Plan is no longer ready")?;

        let checkpoint = self.0.update(cx, |agent, cx| {
            let draft = agent.sessions.get(&id)?.draft_prompt(cx);
            agent.enqueue_save(&id, draft, cx);
            let mut pending = agent.sessions.get(&id)?.pending_save.lock();
            let snapshot = pending.as_mut()?;
            let (sender, receiver) = oneshot::channel();
            snapshot.plan_checkpoint = Some(sender);
            Some(receiver)
        });
        let session = session.downgrade();
        Ok(cx.spawn(async move |cx| {
            let saved = if let Some(checkpoint) = checkpoint {
                checkpoint.await.unwrap_or(false)
            } else {
                false
            };
            let active = parent.read_with(cx, |thread, cx| {
                session.upgrade().is_some_and(|session| {
                    session.read(cx).status() == acp_thread::ThreadStatus::Idle
                        && !session.read(cx).has_unsettled_submissions()
                }) && thread.model() == Some(&model)
                    && thread.profile_id == profile
                    && thread.can_delegate_plan(cx)
                    && thread.work_plan().is_some_and(|plan| {
                        workers
                            .iter()
                            .all(|(index, session)| plan.active(*index, &batch, session))
                    })
            });
            if !saved || !active {
                parent.update(cx, |parent, cx| {
                    if let Some(plan) = parent.work_plan.as_mut() {
                        for (index, session) in &workers {
                            plan.finish_step(*index, &batch, session, WorkStepState::Failed);
                        }
                        cx.notify();
                    }
                });
                anyhow::ensure!(
                    saved,
                    "{}",
                    ui::t("Could not save the plan. No steps were started.")
                );
                anyhow::bail!("{}", ui::t("Plan changed. Review it again."));
            }

            let mut running = FuturesUnordered::new();
            for assignment in assignments {
                running.push(assignment.start(&parent, &batch, cx));
            }
            while let Some((index, session, state, outstanding)) = running.next().await {
                parent.update(cx, |parent, cx| {
                    if let Some(plan) = &mut parent.work_plan
                        && plan.step_execution(index) == Some((&batch, &session))
                    {
                        plan.worker_tokens = plan.worker_tokens.saturating_add(outstanding);
                        plan.finish_step(index, &batch, &session, state);
                        cx.notify();
                    }
                });
            }
            Ok(())
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NativeAgent, ThreadStore, ThreadsDatabase};
    use acp_thread::AgentConnection;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use language_model::LanguageModelToolUseInput;
    use util::{path, path_list::PathList};

    #[gpui::test]
    async fn work_plan_drives_native_parallel_steps_and_retries_only_remaining_work(
        cx: &mut TestAppContext,
    ) {
        let fake = crate::tests::init_test(cx);
        cx.update(|cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = ToolPermissionMode::Allow;
            AgentSettings::override_global(settings, cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), serde_json::json!({}))
            .await;
        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let store = cx.new(|cx| ThreadStore::new(cx));
        let agent = cx.update(|cx| NativeAgent::new(store, Templates::new(), fs.clone(), cx));
        let connection = Rc::new(NativeAgentConnection(agent));
        let session = cx
            .update(|cx| {
                connection.clone().new_session(
                    project,
                    PathList::new(&[Path::new(path!("/project"))]),
                    cx,
                )
            })
            .await
            .expect("create");
        let id = session.read_with(cx, |thread, _| thread.session_id().clone());
        let parent = cx.update(|cx| connection.thread(&id, cx)).expect("thread");
        let model = fake.model("fake");
        parent.update(cx, |parent, cx| {
            parent.set_model(model.clone(), cx);
            parent.set_title("Plan".into(), cx);
            assert!(parent.start_plan(true, cx));
        });
        let send = session.update(cx, |session, cx| {
            session.send(vec!["check project".into()], cx)
        });
        cx.run_until_parked();
        fake.send_last_text(&model, "- [ ] alpha\n- [ ] beta\n- [ ] final");
        fake.end_last(&model);
        send.await.expect("planning");
        cx.run_until_parked();
        let snapshot = parent.update(cx, |parent, cx| {
            assert_eq!(parent.work_plan().expect("draft").steps.len(), 3);
            assert!(parent.edit_work_step(1, "beta".to_owned(), vec![], cx));
            assert!(parent.edit_work_step(2, "final".to_owned(), vec![0, 1], cx));
            parent.set_profile(AgentProfileId(builtin_profiles::MINIMAL.into()), cx);
            assert!(!parent.can_delegate_plan(cx));
            parent.set_profile(AgentProfileId(builtin_profiles::WRITE.into()), cx);
            assert!(parent.can_delegate_plan(cx));
            parent.work_plan().expect("draft").clone()
        });
        let start = |snapshot: &WorkPlan, cx: &mut TestAppContext| {
            cx.update(|cx| connection.execute_plan_batch(&session, snapshot, false, cx))
        };
        let batch = start(&snapshot, cx).expect("parallel execution");
        assert!(start(&snapshot, cx).is_err());
        cx.run_until_parked();
        let requests = fake.pending_completions_for(&model);
        assert_eq!(requests.len(), 2);
        let database = cx
            .update(|cx| ThreadsDatabase::connect(cx))
            .await
            .expect("database");
        let saved = database
            .load_thread(id)
            .await
            .expect("read")
            .expect("snapshot")
            .work_plan
            .expect("checkpoint");
        let (batch_id, _) = saved.step_execution(0).expect("worker");
        assert_eq!(saved.phase, WorkPhase::Running);
        assert_eq!(saved.step_execution(1).expect("worker").0, batch_id);
        assert_eq!(saved.step_state(2), WorkStepState::Blocked);
        parent.read_with(cx, |thread, cx| {
            assert!(thread.plan_read_only());
            assert_eq!(thread.running_subagent_ids(cx).len(), 2);
            assert!(
                !thread
                    .available_tool_names(cx)
                    .iter()
                    .any(|name| name.as_ref() == "terminal")
            );
        });
        for request in &requests {
            let prompt = request.messages.last().expect("prompt").string_contents();
            if prompt.contains("alpha") {
                let input = serde_json::json!({"path": "project/alpha"});
                fake.send_event(
                    &model,
                    request,
                    LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                        id: "create".into(),
                        name: CreateDirectoryTool::NAME.into(),
                        raw_input: input.to_string(),
                        input: LanguageModelToolUseInput::Json(input),
                        is_input_complete: true,
                        thought_signature: None,
                    }),
                );
            }
            fake.end_stream(&model, request);
        }
        cx.run_until_parked();
        assert!(fs.is_dir(Path::new(path!("/project/alpha"))).await);
        assert_eq!(fake.pending_completions_for(&model).len(), 1);
        fake.send_last_text(&model, "done");
        fake.end_last(&model);
        batch.await.expect("batch delivered");
        cx.run_until_parked();
        let snapshot = parent.update(cx, |thread, cx| {
            let plan = thread.work_plan().expect("review");
            assert_eq!(plan.step_state(0), WorkStepState::Review);
            assert_eq!(plan.step_state(1), WorkStepState::Failed);
            assert!(!plan.completed());
            assert!(plan.ready_steps().is_empty());
            assert!(!thread.verify_work_step(0, "stale", "tests".into(), cx));
            assert!(!thread.verify_work_step(0, batch_id, " ".into(), cx));
            assert!(thread.verify_work_step(0, batch_id, "tests".into(), cx));
            assert!(!thread.revise_unfinished_step(0, batch_id, "again".into(), cx));
            assert!(thread.revise_unfinished_step(1, batch_id, "remaining".into(), cx));
            let plan = thread.work_plan().expect("retry");
            assert_eq!(plan.ready_steps(), [1]);
            assert_eq!(plan.evidence(0), Some("tests"));
            plan.clone()
        });
        let retry = start(&snapshot, cx).expect("explicit retry");
        cx.run_until_parked();
        let pending = fake.pending_completions_for(&model);
        assert_eq!(pending.len(), 1);
        let prompt = pending
            .first()
            .expect("retry")
            .messages
            .last()
            .expect("prompt")
            .string_contents();
        assert!(
            prompt.contains("remaining") && !prompt.contains("alpha") && !prompt.contains("beta")
        );
        parent.update(cx, |parent, cx| parent.pause_plan(cx));
        retry.await.expect("cancellation acknowledged");
        cx.run_until_parked();
        let snapshot = parent.update(cx, |parent, cx| {
            let plan = parent.work_plan().expect("paused");
            assert_eq!(plan.phase, WorkPhase::Paused);
            assert_eq!(plan.requests, 4);
            assert_eq!(plan.step_state(1), WorkStepState::Unknown);
            assert!(plan.ready_steps().is_empty());
            let retry_batch = plan.step_execution(1).expect("retry").0.to_owned();
            assert_ne!(retry_batch, batch_id);
            assert!(!parent.verify_work_step(1, batch_id, "stale".into(), cx));
            assert!(parent.verify_work_step(1, &retry_batch, "confirmed local result".into(), cx));
            assert_eq!(parent.work_plan().expect("confirmed").ready_steps(), [2]);
            parent.work_plan().expect("confirmed").clone()
        });
        let final_step = start(&snapshot, cx).expect("approved after interruption");
        cx.run_until_parked();
        fake.send_last_text(&model, "verified");
        fake.end_last(&model);
        final_step.await.expect("final result");
        cx.run_until_parked();
        parent.update(cx, |parent, cx| {
            let plan = parent.work_plan().expect("waiting for user");
            assert!(!plan.completed());
            let batch = plan.step_execution(2).expect("last").0.to_owned();
            assert!(parent.verify_work_step(2, &batch, "manual test".into(), cx));
            let plan = parent.work_plan().expect("reviewed");
            assert!(plan.completed());
            assert_eq!(plan.verified_count(), 3);
            assert!(plan.ready_steps().is_empty());
        });
    }
}
