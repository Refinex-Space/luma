use super::*;

#[cfg(unix)]
const SAMPLE: &str = r#"export LC_ALL=C PATH=/usr/bin:/bin:/usr/sbin:/sbin
cpu_sample() { awk '/^cpu / {printf "cpu %.0f %.0f\n", $2+$3+$4+$5+$6+$7+$8+$9, $5+$6; exit}' /proc/stat; }
cpu_sample
awk '/^MemTotal:/ {total=$2} /^MemAvailable:/ {available=$2} END {if(total && available!="") print "memory",total,available}' /proc/meminfo
awk '{print "load",$1;exit}' /proc/loadavg
df -Pk / | awk 'NR==2 {sub(/%$/,"",$5); print "disk",$5}'
if command -v systemctl >/dev/null; then
  systemctl list-units --no-legend --no-pager --all --plain --type=service | awk '$3=="active" {ok++} $3=="failed" {failed++} END {if(NR) print "services",ok+0,failed+0}'
fi
sleep 1
cpu_sample
"#;

#[derive(Default)]
pub(super) struct Monitor {
    pub open: bool,
    task: Option<Task<()>>,
    sample: Option<Sample>,
    failed: bool,
}

#[derive(Default)]
struct Sample {
    timestamp: String,
    cpu: Option<f64>,
    memory: Option<f64>,
    disk: Option<f64>,
    load: Option<f64>,
    services: Option<(u32, u32)>,
}

#[cfg(any(unix, test))]
fn percentage(total: f64, free: f64) -> Option<f64> {
    (total.is_finite() && total > 0.0 && (0.0..=total).contains(&free))
        .then(|| 100.0 * (1.0 - free / total))
}

#[cfg(any(unix, test))]
fn parse(output: &str) -> Result<Sample> {
    let mut result = Sample {
        timestamp: chrono::Utc::now().format("%H:%M:%S UTC").to_string(),
        ..Sample::default()
    };
    let mut initial = None;
    for line in output.lines().take(16) {
        let mut columns = line.split_ascii_whitespace();
        let (Some(key), Some(value)) = (columns.next(), columns.next()) else {
            continue;
        };
        if key == "services" {
            if let (Ok(active), Some(failed)) =
                (value.parse(), columns.next().and_then(|v| v.parse().ok()))
            {
                result.services = Some((active, failed));
            }
            continue;
        }
        let Ok(value) = value.parse::<f64>() else {
            continue;
        };
        if !value.is_finite() || value < 0.0 {
            continue;
        }
        let other = columns.next().and_then(|value| value.parse::<f64>().ok());
        match (key, other) {
            ("cpu", Some(idle)) if (0.0..=value).contains(&idle) => {
                if let Some((total, previous_idle)) = initial {
                    result.cpu = percentage(value - total, idle - previous_idle);
                } else {
                    initial = Some((value, idle));
                }
            }
            ("memory", Some(available)) => result.memory = percentage(value, available),
            ("load", _) if value < 1_000_000.0 => result.load = Some(value),
            ("disk", _) if value <= 100.0 => result.disk = Some(value),
            _ => {}
        }
    }
    ensure!(
        result.cpu.is_some()
            || result.memory.is_some()
            || result.disk.is_some()
            || result.load.is_some()
            || result.services.is_some(),
        "No system information available"
    );
    Ok(result)
}

impl Monitor {
    pub fn stop(&mut self) {
        self.task = None;
    }
}

impl ShellTab {
    #[cfg(unix)]
    fn monitor_command(&self, cx: &App) -> Result<tokio::process::Command> {
        ensure!(
            self.connected && !self.showing_previous,
            "SSH session has ended"
        );
        if let Some(session) = self.session.as_ref() {
            return session.diagnostic_command(&self.instance, SAMPLE);
        }
        let panel = self.panel.upgrade().context("SSH session has ended")?;
        let link = panel
            .read(cx)
            .links
            .get(&self.instance.id)
            .filter(|link| {
                link.generation == self.shared_generation.unwrap_or(self.generation)
                    && link.configuration == self.key
            })
            .context("SSH session has ended")?;
        link.command(SAMPLE)
    }

    pub(crate) fn toggle_overview(&mut self, cx: &mut Context<Self>) {
        self.monitor.open = !self.monitor.open;
        if self.monitor.open {
            self.refresh_overview(cx);
        } else {
            self.monitor.stop();
        }
        cx.notify();
    }

    pub(super) fn refresh_overview(&mut self, cx: &mut Context<Self>) {
        self.monitor.stop();
        self.monitor.failed = false;
        #[cfg(unix)]
        {
            let Ok(command) = self.monitor_command(cx) else {
                self.monitor.failed = true;
                cx.notify();
                return;
            };
            let generation = self.generation;
            self.monitor.task = Some(cx.spawn(async move |this, cx| {
                let result = Tokio::spawn_result(cx, async move {
                    let raw = tokio::time::timeout(Duration::from_secs(10), ops::execute(command))
                        .await??;
                    let report: serde_json::Value = serde_json::from_str(&raw)?;
                    ensure!(
                        report["success"] == true && report["truncated"] == false,
                        "System information unavailable"
                    );
                    parse(
                        report["untrusted_stdout"]
                            .as_str()
                            .context("System information unavailable")?,
                    )
                })
                .await;
                this.update(cx, |this, cx| {
                    if this.generation != generation || !this.connected || !this.monitor.open {
                        return;
                    }
                    this.monitor.stop();
                    match result {
                        Ok(sample) => this.monitor.sample = Some(sample),
                        Err(_) => this.monitor.failed = true,
                    }
                    cx.notify();
                })
                .log_err();
            }));
        }
        #[cfg(not(unix))]
        {
            self.monitor.failed = true;
        }
        cx.notify();
    }

    pub(super) fn overview(&self, cx: &Context<Self>) -> AnyElement {
        let monitor = &self.monitor;
        let mut row = h_flex()
            .w_full()
            .px_2()
            .py_1()
            .gap_2()
            .flex_wrap()
            .flex_none()
            .bg(cx.theme().colors().editor_background)
            .border_b_1()
            .border_color(cx.theme().colors().border);
        let label = |value: String| Label::new(value).size(LabelSize::Small).color(Color::Muted);
        if let Some(sample) = &monitor.sample {
            for (name, value) in [
                (t("CPU"), sample.cpu),
                (t("Memory"), sample.memory),
                (t("Disk"), sample.disk),
            ] {
                if let Some(value) = value {
                    row = row.child(label(format!("{name} {value:.0}%")));
                }
            }
            if let Some(load) = sample.load {
                row = row.child(label(format!("{} {load:.2}", t("Load"))));
            }
            if let Some((active, failed)) = sample.services {
                row = row.child(label(format!("{} {active}", t("Active services"))));
                if failed > 0 {
                    row = row.child(
                        label(format!("{} {failed}", t("Failed services"))).color(Color::Error),
                    );
                }
            }
            row = row.child(label(sample.timestamp.clone()).size(LabelSize::XSmall));
            if !self.connected || monitor.failed {
                row = row.child(label(t("Stale").to_owned()).color(Color::Warning));
            }
        }
        if monitor.failed {
            row = row
                .child(label(t("System information unavailable").to_owned()).color(Color::Warning));
        }
        if monitor.task.is_some() {
            row = row.child(label(t("Loading…").to_owned()));
        }
        row.child(div().flex_1())
            .when(self.connected && monitor.task.is_none(), |row| {
                row.child(
                    control("refresh-monitor", IconName::RotateCw, t("Refresh"))
                        .on_click(cx.listener(|this, _, _, cx| this.refresh_overview(cx))),
                )
            })
            .child(
                control("close-monitor", IconName::Close, t("Close"))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_overview(cx))),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_uses_deltas_and_does_not_invent_missing_metrics() -> Result<()> {
        let sample =
            parse("cpu 100 50\nload 0.1\ndisk 56\nmemory 1024 512\nservices 3 1\ncpu 120 55")?;
        assert_eq!(sample.cpu, Some(75.0));
        assert_eq!(sample.memory, Some(50.0));
        assert_eq!(sample.disk, Some(56.0));
        assert_eq!(sample.services, Some((3, 1)));
        let sample = parse("cpu 100 50\ncpu 50 70\nload 1\nmemory 10 20")?;
        assert!(sample.cpu.is_none());
        assert!(sample.memory.is_none());
        assert!(sample.disk.is_none());
        assert!(parse("bad data\nload NaN\ndisk 200\nservices x 3").is_err());
        Ok(())
    }
}
