use super::*;

struct Check {
    ticket: Arc<()>,
    finished: Shared<Task<()>>,
}

#[derive(Default)]
pub(super) struct BreakpointWork {
    // The next pause may supersede a stack lookup. Once the hit is known,
    // its replacement must run independently, even if that pause is gone.
    lookups: HashMap<Option<ThreadId>, Check>,
    removals: HashMap<Arc<Path>, Check>,
    retry: HashSet<Arc<Path>>,
}

impl Session {
    pub(super) fn retire_hits(&mut self, thread: Option<ThreadId>, cx: &mut Context<Self>) {
        self.breakpoint_work
            .lookups
            .retain(|other, _| thread.is_some() && other.is_some() && thread != *other);
        self.breakpoint_store.update(cx, |store, cx| {
            store.retire_temporary_hits(self.id, thread, cx)
        });
    }

    pub(super) fn archive_pause(&mut self, event: &StoppedEvent, cx: &mut Context<Self>) {
        let thread = event.thread_id.map(ThreadId);
        let all = event.all_threads_stopped.unwrap_or_default() || thread.is_none();
        // Capture resumes before push_to_history moves the old snapshot. A
        // fast VM can stop on the next line before acknowledging Continue.
        let affected = self
            .active_snapshot
            .thread_states
            .pending_resumes
            .iter()
            .filter(|(id, pending)| all || !pending.single_thread || Some(**id) == thread)
            .map(|(&id, &pending)| (id, pending))
            .collect::<Vec<_>>();
        if affected
            .iter()
            .any(|(_, pending)| pending.sent && !pending.single_thread)
        {
            // The new stop can be local even if the previous one suspended
            // the whole VM. Reset that baseline before stopping this thread.
            self.retire_hits(None, cx);
            self.active_snapshot.thread_states.continue_all_threads();
            self.clear_active_debug_line(cx);
        } else {
            for (id, pending) in affected {
                if pending.sent {
                    self.retire_hits(Some(id), cx);
                    self.active_snapshot.thread_states.continue_thread(id);
                } else {
                    // A new stop on a different thread must cancel a queued
                    // Resume All, without leaving the original thread running.
                    self.active_snapshot.thread_states.stop_thread(id);
                }
            }
        }
        let independent =
            (!all && self.has_ever_stopped()).then(|| self.active_snapshot.thread_states.clone());
        self.push_to_history();
        if let Some(threads) = independent {
            self.active_snapshot.thread_states = threads;
        }
    }

    pub(super) fn check_breakpoint_stop(&mut self, event: &StoppedEvent, cx: &mut Context<Self>) {
        let thread = event.thread_id.map(ThreadId);
        self.breakpoint_work.lookups.remove(&thread);
        let Some(local) = self.breakpoint_adapter() else {
            return;
        };
        let targets = (!self.ignore_breakpoints)
            .then(|| {
                self.breakpoint_store.read(cx).stop_targets(
                    self.id,
                    event,
                    local.run_to_target.as_deref(),
                    cx,
                )
            })
            .flatten();
        let Some(targets) = targets else {
            self.clear_run_to_position(cx);
            return;
        };
        if !targets.needs_frame() {
            let paths = self
                .breakpoint_store
                .update(cx, |store, cx| store.mark_temporary_hits(targets, None, cx));
            self.remove_adapter_targets(paths, cx);
            return;
        }
        let Some(thread_id) = event.thread_id else {
            return;
        };
        let query = local.request(StackTraceCommand {
            thread_id,
            start_frame: Some(0),
            levels: Some(1),
        });
        let ticket = Arc::new(());
        let pause = ticket.clone();
        let finished = cx
            .spawn(async move |session, cx| {
                let timeout = cx.background_executor().timer(Duration::from_secs(3));
                let result = futures::select_biased! {
                    frames = query.fuse() => frames,
                    _ = timeout.fuse() => Err(anyhow!("timed out reading the stopped frame")),
                };
                session
                    .update(cx, |session, cx| {
                        let current = session
                            .breakpoint_work
                            .lookups
                            .get(&thread)
                            .is_some_and(|check| Arc::ptr_eq(&check.ticket, &pause));
                        if !current {
                            return;
                        }
                        session.breakpoint_work.lookups.remove(&thread);
                        if session.breakpoint_adapter().is_none() || session.ignore_breakpoints {
                            session.clear_run_to_position(cx);
                            return;
                        }
                        match result {
                            Ok(frames) => {
                                let paths = session.breakpoint_store.update(cx, |store, cx| {
                                    store.mark_temporary_hits(targets, frames.first(), cx)
                                });
                                session.remove_adapter_targets(paths, cx);
                            }
                            Err(error) => {
                                session.clear_run_to_position(cx);
                                session.append_console_output(
                                    [format!(
                                        "Could not identify temporary breakpoint: {error}\n"
                                    )],
                                    cx,
                                );
                            }
                        }
                    })
                    .log_err();
            })
            .shared();
        self.breakpoint_work
            .lookups
            .insert(thread, Check { ticket, finished });
    }

    fn remove_adapter_targets(&mut self, mut paths: Vec<Arc<Path>>, cx: &mut Context<Self>) {
        if let Some(target) = self
            .as_running_mut()
            .and_then(|local| local.run_to_target.take())
            && !paths.contains(&target.path)
        {
            paths.push(target.path.clone());
        }
        for path in paths {
            self.remove_adapter_target(path, cx);
        }
    }

    pub(super) fn remove_adapter_target(&mut self, path: Arc<Path>, cx: &mut Context<Self>) {
        let Some(local) = self.breakpoint_adapter() else {
            return;
        };
        let request = local.replace_breakpoints(
            path.clone(),
            BreakpointUpdatedReason::TemporaryHit(self.id),
            self.ignore_breakpoints,
            &self.breakpoint_store,
            cx,
        );
        let ticket = Arc::new(());
        let owner = ticket.clone();
        let source = path.clone();
        let finished = cx
            .spawn(async move |session, cx| {
                let result = request.await;
                session
                    .update(cx, |session, cx| {
                        if session
                            .breakpoint_work
                            .removals
                            .get(&source)
                            .is_none_or(|check| !Arc::ptr_eq(&check.ticket, &owner))
                        {
                            return;
                        }
                        session.breakpoint_work.removals.remove(&source);
                        match result {
                            Ok(()) => {
                                session.breakpoint_work.retry.remove(&source);
                            }
                            Err(error) => {
                                session.breakpoint_work.retry.insert(source);
                                session.append_console_output(
                                    [format!(
                                        "Could not remove breakpoint. Resume to retry: {error}\n"
                                    )],
                                    cx,
                                );
                            }
                        }
                    })
                    .log_err();
            })
            .shared();
        self.breakpoint_work
            .removals
            .insert(path, Check { ticket, finished });
    }

    pub(super) fn wait_for_breakpoints(&self, cx: &mut Context<Self>) -> Option<Task<Result<()>>> {
        let work = &self.breakpoint_work;
        if work.lookups.is_empty() && work.removals.is_empty() && work.retry.is_empty() {
            return None;
        }
        Some(cx.spawn(async move |session, cx| {
            let mut retried = false;
            loop {
                let tasks = session.read_with(cx, |session, _| {
                    let work = &session.breakpoint_work;
                    work.lookups
                        .values()
                        .chain(work.removals.values())
                        .map(|check| check.finished.clone())
                        .collect::<Vec<_>>()
                })?;
                if !tasks.is_empty() {
                    futures::future::join_all(tasks).await;
                    continue;
                }
                let failed =
                    session.read_with(cx, |session, _| session.breakpoint_work.retry.clone())?;
                if failed.is_empty() {
                    return Ok(());
                }
                if retried {
                    bail!("temporary breakpoint removal failed");
                }
                retried = true;
                session.update(cx, |session, cx| {
                    for path in failed {
                        session.remove_adapter_target(path, cx);
                    }
                })?;
            }
        }))
    }

    pub(super) fn request_resume<T: LocalDapCommand + PartialEq + Eq + Hash>(
        &mut self,
        thread: ThreadId,
        generation: u64,
        request: T,
        process: impl FnOnce(&mut Self, Result<T::Response>, &mut Context<Self>) -> Option<T::Response>
        + 'static,
        cx: &mut Context<Self>,
    ) -> Task<Option<T::Response>> {
        let Some(ready) = self.wait_for_breakpoints(cx) else {
            if !self
                .active_snapshot
                .thread_states
                .dispatch_resume(thread, generation)
            {
                return Task::ready(None);
            }
            return self.request(request, process, cx);
        };
        cx.spawn(async move |session, cx| {
            let result = ready.await;
            let request = session
                .update(cx, |session, cx| {
                    if session.breakpoint_adapter().is_none()
                        || !session
                            .active_snapshot
                            .thread_states
                            .dispatch_resume(thread, generation)
                    {
                        return Task::ready(None);
                    }
                    match result {
                        Ok(()) => session.request(request, process, cx),
                        Err(error) => Task::ready(process(session, Err(error), cx)),
                    }
                })
                .log_err()?;
            request.await
        })
    }
}
