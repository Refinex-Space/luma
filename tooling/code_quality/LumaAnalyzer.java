import com.google.gson.Gson;
import com.google.gson.GsonBuilder;
import java.io.*;
import java.net.URI;
import java.nio.charset.Charset;
import java.nio.file.*;
import java.util.*;
import java.util.concurrent.TimeUnit;
import java.util.stream.Collectors;
import org.sonarsource.sonarlint.core.analysis.AnalysisEngine;
import org.sonarsource.sonarlint.core.analysis.api.*;
import org.sonarsource.sonarlint.core.analysis.command.AnalyzeCommand;
import org.sonarsource.sonarlint.core.commons.Version;
import org.sonarsource.sonarlint.core.commons.api.SonarLanguage;
import org.sonarsource.sonarlint.core.commons.api.TextRange;
import org.sonarsource.sonarlint.core.commons.log.LogOutput;
import org.sonarsource.sonarlint.core.commons.log.SonarLintLogger;
import org.sonarsource.sonarlint.core.commons.progress.ProgressMonitor;
import org.sonarsource.sonarlint.core.plugin.commons.LoadedPlugins;
import org.sonarsource.sonarlint.core.plugin.commons.PluginsLoader;
import org.sonarsource.sonarlint.core.rule.extractor.SonarLintRuleDefinition;
import org.sonarsource.sonarlint.core.rule.extractor.RulesDefinitionExtractor;

import static java.nio.charset.StandardCharsets.UTF_8;
import static org.sonarsource.sonarlint.core.commons.api.SonarLanguage.*;

public final class LumaAnalyzer {
    private static final Gson JSON_CODEC = new GsonBuilder().serializeNulls().disableHtmlEscaping().create();
    private static final Set<SonarLanguage> LANGUAGES = EnumSet.of(JAVA, JS, TS, CSS, HTML, XML,
        PHP, GO, KOTLIN, PYTHON, YAML, JSON, TERRAFORM, DOCKER, KUBERNETES, CLOUDFORMATION, AZURERESOURCEMANAGER);
    private static final Set<String> PLUGINS = Set.of("java", "javasymbolicexecution", "js", "html",
        "xml", "php", "go", "kotlin", "python", "iac");

    private record Request(long id, String root, String path, String text, String language,
                           boolean test, Map<String, String> properties, Map<String, Rule> rules) {}
    private record Rule(Boolean enabled, Map<String, String> parameters) {}
    private record Response(long id, List<Finding> issues, String error, String degraded) {}
    private record Finding(String rule, String name, String severity, String kind, String message, int[] range,
                           String description, String impacts, List<Fix> fixes, List<Location> related) {}
    private record Location(String message, int[] range) {}
    private record Fix(String message, List<Edit> edits) {}
    private record Edit(int[] range, String text) {}

    private record Input(Path path, String relativePath, String contents, SonarLanguage language,
                         boolean isTest) implements ClientInputFile {
        @SuppressWarnings("deprecation")
        public String getPath() { return path.toString(); }
        public Charset getCharset() { return UTF_8; }
        public <G> G getClientObject() { return null; }
        public InputStream inputStream() { return new ByteArrayInputStream(contents.getBytes(UTF_8)); }
        public URI uri() { return path.toUri(); }
        public boolean isDirty() { return true; }
    }

    // Analyzer messages and stack traces can contain complete source lines.
    private static final class Status implements LogOutput {
        volatile boolean failed;
        volatile boolean incomplete;
        volatile boolean noInputs;
        @Override
        public void log(String message, Level level, String trace) {
            // SonarJS reports a missing on-disk TS input and its stack on separate
            // lines before it retries with the in-memory file, without a program.
            if (message != null && (message.startsWith("Error: No inputs were found in config file")
                || message.startsWith("No inputs were found in config file"))) {
                noInputs = true;
            } else if (noInputs && message != null && message.startsWith("    at ")) {
                return;
            } else if (message != null && (message.startsWith("Unresolved imports") || message.startsWith("Unresolved types")
                || message.startsWith("Dependencies/libraries were not provided")
                || message.startsWith("Analyzing ") && message.endsWith("without tsconfig"))) {
                incomplete = true;
            } else if (level == Level.ERROR) {
                failed = true;
            }
        }
    }

    private final AnalysisEngine engine;
    private final Map<String, SonarLintRuleDefinition> definitions;
    private final Status status;

    private LumaAnalyzer(LoadedPlugins plugins, Path work, Path node, Status status) {
        this.status = status;
        definitions = new RulesDefinitionExtractor()
            .extractRules(plugins.getAllPluginInstancesByKeys(), LANGUAGES, false, false).stream()
            .collect(Collectors.toMap(SonarLintRuleDefinition::getKey, rule -> rule));
        var config = AnalysisEngineConfiguration.builder().setClientPid(ProcessHandle.current().pid())
            .setWorkDir(work).setNodeJs(node).build();
        engine = new AnalysisEngine(config, plugins, status);
    }

    private static Optional<Version> nodeVersion(Path node) throws Exception {
        if (node == null) return Optional.empty();
        var process = new ProcessBuilder(node.toString(), "--version").start();
        try {
            if (!process.waitFor(5, TimeUnit.SECONDS) || process.exitValue() != 0) return Optional.empty();
            String value = new String(process.getInputStream().readNBytes(64), UTF_8).strip();
            return Optional.of(Version.create(value.replaceFirst("^v", "")));
        } finally {
            process.destroyForcibly();
        }
    }

    public static void main(String[] args) throws Exception {
        var out = new PrintWriter(System.out, true, UTF_8);
        System.setOut(new PrintStream(OutputStream.nullOutputStream()));
        System.setErr(new PrintStream(OutputStream.nullOutputStream()));
        var status = new Status();
        SonarLintLogger.setTarget(status);
        Path directory = Path.of(args[0]);
        Path work = Files.createDirectories(Path.of(args[1]));
        Path node = args.length > 2 ? Path.of(args[2]) : null;
        var jars = PLUGINS.stream().map(name -> directory.resolve("sonar" + name + ".jar"))
            .filter(path -> Files.isRegularFile(path, LinkOption.NOFOLLOW_LINKS)).collect(Collectors.toSet());
        var config = new PluginsLoader.Configuration(jars, LANGUAGES, false, nodeVersion(node));
        try (var plugins = new PluginsLoader().load(config, Set.of()).getLoadedPlugins()) {
            var analyzer = new LumaAnalyzer(plugins, work, node, status);
            try (var input = new BufferedReader(new InputStreamReader(System.in, UTF_8))) {
                for (String line; (line = input.readLine()) != null; ) {
                    long id = 0;
                    try {
                        var request = JSON_CODEC.fromJson(line, Request.class);
                        id = request.id;
                        out.println(JSON_CODEC.toJson(analyzer.analyze(request)));
                    } catch (Exception error) {
                        out.println(JSON_CODEC.toJson(new Response(id, List.of(), "Cannot analyze this file ("
                            + error.getClass().getSimpleName() + ")", null)));
                    }
                    if (out.checkError()) break;
                }
            } finally {
                analyzer.engine.stop();
            }
        }
    }

    private List<ActiveRule> activeRules(SonarLanguage language, Map<String, Rule> settings) {
        Set<SonarLanguage> applicable = switch (language) {
            case YAML -> EnumSet.of(KUBERNETES, CLOUDFORMATION);
            case JSON -> EnumSet.of(AZURERESOURCEMANAGER, CLOUDFORMATION);
            default -> EnumSet.of(language);
        };
        var result = new ArrayList<ActiveRule>();
        for (var definition : definitions.values()) {
            if (!applicable.contains(definition.getLanguage())) continue;
            var override = settings == null ? null : settings.get(definition.getKey());
            if (!(override != null && override.enabled != null ? override.enabled : definition.isActiveByDefault())) continue;
            var active = new ActiveRule(definition.getKey(), definition.getLanguage().getSonarLanguageKey());
            var parameters = new HashMap<>(definition.getDefaultParams());
            if (override != null && override.parameters != null) {
                if (!definition.getParams().keySet().containsAll(override.parameters.keySet())) {
                    throw new IllegalArgumentException("Unknown rule parameter");
                }
                parameters.putAll(override.parameters);
            }
            active.setParams(parameters);
            result.add(active);
        }
        return result;
    }

    private Response analyze(Request request) throws Exception {
        status.failed = status.incomplete = status.noInputs = false;
        Path root = Path.of(request.root).normalize();
        Path path = Path.of(request.path).normalize();
        if (!root.isAbsolute() || !path.startsWith(root) || path.equals(root)
            || !path.getParent().toRealPath().startsWith(root.toRealPath()) || Files.isSymbolicLink(path)) {
            return new Response(request.id, List.of(), "Invalid local file", null);
        }
        var language = SonarLanguage.forKey(request.language).orElseThrow();
        var active = activeRules(language, request.rules);
        if (active.isEmpty()) return new Response(request.id, List.of(), "No active analyzer rules for this language", null);
        var file = new Input(path, root.relativize(path).toString().replace(File.separatorChar, '/'),
            request.text, language, request.test);
        var config = AnalysisConfiguration.builder().setBaseDir(root).addInputFiles(file).addActiveRules(active);
        String degraded = null;
        if (language == JAVA) {
            var model = JavaModel.resolve(root, path, request.test, request.properties);
            config.putAllExtraProperties(model.properties());
            degraded = model.degraded();
        }
        List<Issue> issues = Collections.synchronizedList(new ArrayList<>());
        var result = engine.post(new AnalyzeCommand(null, config.build(), issues::add, null), new ProgressMonitor(null)).get();
        if (result.indexedFileCount() != 1 || result.languagePerFile().get(file) != language
            || !result.failedAnalysisFiles().isEmpty() || status.failed || status.noInputs && !status.incomplete) {
            return new Response(request.id, List.of(), "Analyzer could not parse or index this file", null);
        }
        if (status.incomplete && degraded == null) degraded = "Incomplete type information";
        if (issues.isEmpty() && (language == JSON || language == YAML)) {
            degraded = "Only supported infrastructure templates have active rules for this file type";
        }
        if (issues.size() > 250) {
            degraded = (degraded == null ? "" : degraded + ". ") + "Only the first 250 findings are shown";
        }
        var findings = issues.stream().filter(issue -> issue.getInputFile() == file)
            .limit(250).map(this::finding).toList();
        return new Response(request.id, findings, null, degraded);
    }

    private static int[] range(TextRange range) {
        if (range == null) return new int[4];
        return new int[] {range.getStartLine() - 1, range.getStartLineOffset(),
            range.getEndLine() - 1, range.getEndLineOffset()};
    }

    private Finding finding(Issue issue) {
        var rule = definitions.get(issue.getRuleKey());
        var fixes = new ArrayList<Fix>();
        for (var fix : issue.quickFixes()) {
            if (fix.inputFileEdits().stream().anyMatch(edit -> edit.target() != issue.getInputFile())) continue;
            var edits = fix.inputFileEdits().stream().flatMap(edit -> edit.textEdits().stream())
                .map(edit -> new Edit(range(edit.range()), edit.newText())).toList();
            if (!edits.isEmpty()) fixes.add(new Fix(Objects.toString(fix.message(), ""), edits));
        }
        var related = issue.flows().stream().flatMap(flow -> flow.locations().stream())
            .filter(location -> location.getInputFile() == issue.getInputFile()).limit(32)
            .map(location -> new Location(Objects.toString(location.getMessage(), ""), range(location.getTextRange())))
            .toList();
        var impacts = new TreeMap<>(rule.getDefaultImpacts());
        impacts.putAll(issue.getOverriddenImpacts());
        return new Finding(rule.getKey(), rule.getName(), rule.getDefaultSeverity().name(), rule.getType().name(),
            Objects.toString(issue.getMessage(), rule.getName()), range(issue.getTextRange()), description(rule, issue),
            impacts.entrySet().stream().map(entry -> entry.getKey() + " " + entry.getValue())
                .collect(Collectors.joining(", ")), fixes, related);
    }

    private static String description(SonarLintRuleDefinition rule, Issue issue) {
        String html = rule.getHtmlDescription();
        if (html == null || html.isBlank()) {
            html = rule.getDescriptionSections().stream()
                .filter(section -> section.getContext().isEmpty()
                    || section.getContext().map(context -> context.getKey()).equals(issue.getRuleDescriptionContextKey()))
                .map(section -> section.getHtmlContent()).collect(Collectors.joining("\n"));
        }
        String text = html.replaceAll("(?i)</?(?:p|li|h[1-6]|br|pre|div|tr)\\b[^>]*>", "\n")
            .replaceAll("<[^>]+>", "").replaceAll("\\n{3,}", "\n\n")
            .replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"")
            .replace("&nbsp;", " ").replace("&#39;", "'").replace("&amp;", "&").strip();
        return text.length() > 6000 ? text.substring(0, 6000) + "…" : text;
    }
}
