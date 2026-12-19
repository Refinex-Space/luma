import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.*;
import java.util.regex.Pattern;
import javax.xml.XMLConstants;
import javax.xml.parsers.DocumentBuilder;
import javax.xml.parsers.DocumentBuilderFactory;
import javax.xml.parsers.ParserConfigurationException;

import org.w3c.dom.Element;
import org.xml.sax.SAXException;
import org.xml.sax.helpers.DefaultHandler;

import static java.nio.file.LinkOption.NOFOLLOW_LINKS;

/**
 * Builds the compile or test classpath from static POMs and exact local artifacts.
 * All caches belong to one scan so that a subsequent build can repair missing context.
 *
 * @author refinex
 */
final class MavenModel {
    /**
     * Paths passed to Sonar must be literal single entries in a comma-separated list.
     */
    private static final Pattern UNSAFE = Pattern.compile("[,*?\"\\p{Cntrl}]");

    /**
     * Repository coordinates must be safe single path components on all supported platforms.
     */
    private static final Pattern PART = Pattern.compile("[A-Za-z0-9_+-][A-Za-z0-9_.+-]{0,127}");

    /**
     * Root of the trusted worktree.
     */
    private final Path root;

    /**
     * Host-selected repository, absent when the host cannot provide one.
     */
    private final Path repository;

    /**
     * Stable diagnostic reasons for the active source set.
     */
    private final Set<String> missing = new LinkedHashSet<>();

    /**
     * Reused for sequential parsing with external entities disabled.
     */
    private final DocumentBuilder parser;

    /**
     * Project and repository files already inspected, including failed lookups.
     */
    private final Map<Path, Element> documents = new HashMap<>();

    /**
     * Reactor entries indexed by exact coordinates, retaining collisions.
     */
    private final Map<Gav, List<Path>> modules = new HashMap<>();

    /**
     * Imported management entries already interpolated in the BOM's own context.
     */
    private final Map<Path, Map<String, Dependency>> management = new HashMap<>();

    /**
     * Limits recursion across both parent and BOM references.
     */
    private final Set<Path> resolving = new HashSet<>();

    /**
     * Remaining descriptor budget in bytes, including a markup allowance for DOM nodes.
     */
    private int remainingBytes = 8 * 1024 * 1024;

    /**
     * Bounds repeated work even for small POMs with extensive imports or exclusions.
     */
    private int remainingEntries = 65536;

    /**
     * Collects Maven context without invoking project code or the Maven executable.
     *
     * @param root trusted worktree root
     * @param module directory containing the current POM
     * @param test whether to include runtime and test scopes
     * @param repository local Maven cache, or null for worktree-only lookup
     * @param properties receives supported Java compiler levels
     * @param libraries receives absolute classpath entries
     * @param missing receives reasons for incomplete context
     */
    static void resolve(
            Path root, Path module, boolean test, Path repository,
            Map<String, String> properties, Set<String> libraries, Set<String> missing
    ) {
        try {
            var resolver = new MavenModel(root, repository);
            var project = resolver.load(module.resolve("pom.xml"), true);
            if (project == null) {
                missing.add("project metadata");
                return;
            }
            resolver.levels(project, properties);
            resolver.index(module);
            resolver.collect(project, test, libraries);
            missing.addAll(resolver.missing);
        } catch (ParserConfigurationException | IllegalArgumentException invalid) {
            missing.add("project metadata");
        } catch (IOException limit) {
            missing.add("Maven model within limits");
        }
    }

    /**
     * Configures a request-local XML parser with no external resource access.
     *
     * @param root trusted worktree root
     * @param repository optional directory containing previously downloaded artifacts
     * @throws ParserConfigurationException if the parser cannot disable document types
     */
    private MavenModel(Path root, Path repository)
            throws ParserConfigurationException {
        this.root = root;
        this.repository = repository;
        var factory = DocumentBuilderFactory.newDefaultInstance();
        factory.setFeature("http://apache.org/xml/features/disallow-doctype-decl", true);
        factory.setAttribute(XMLConstants.ACCESS_EXTERNAL_DTD, "");
        factory.setAttribute(XMLConstants.ACCESS_EXTERNAL_SCHEMA, "");
        factory.setAttribute("jdk.xml.maxElementDepth", 64);
        factory.setExpandEntityReferences(false);
        parser = factory.newDocumentBuilder();
        parser.setErrorHandler(new DefaultHandler());
    }

    /**
     * Identifies a reactor module or one version of a repository artifact.
     *
     * @param group Maven group identifier
     * @param artifact artifact identifier without packaging or classifier
     * @param version exact version, possibly empty for an unversioned local module
     * @author refinex
     */
    private record Gav(String group, String artifact, String version) {
        /**
         * Provides the identifier used by Maven exclusions.
         *
         * @return group and artifact joined with a colon
         */
        String name() {
            return group + ":" + artifact;
        }
    }

    /**
     * Preserves raw parent declarations for interpolation with child overrides.
     *
     * @param path location of the leaf POM
     * @param id effective project coordinates
     * @param lineage POMs ordered from the oldest parent to the leaf
     * @param properties inherited properties including project aliases
     * @author refinex
     */
    private record Project(Path path, Gav id, List<Element> lineage,
                           Map<String, String> properties) {
    }

    /**
     * Dependency or management declaration in the declaring project's context.
     *
     * @param id requested Maven coordinates
     * @param type packaging, defaulting to jar
     * @param classifier optional artifact variant
     * @param scope scope before the implicit compile default
     * @param optional whether consumers may omit the dependency
     * @param exclusions excluded group and artifact pairs, including wildcards
     * @author refinex
     */
    private record Dependency(Gav id, String type, String classifier, String scope,
                              String optional, Set<String> exclusions) {
        /**
         * Separates managed variants of the same artifact.
         *
         * @return Maven dependency management key
         */
        String key() {
            return id.name() + ":" + type + ":" + classifier;
        }

        /**
         * Fills undeclared fields while preserving exclusions on both sides.
         *
         * @param fallback lower-priority management or dependency declaration, possibly null
         * @return merged declaration
         */
        Dependency defaults(Dependency fallback) {
            if (fallback == null)
                return this;
            var merged = new HashSet<>(exclusions);
            merged.addAll(fallback.exclusions);
            return new Dependency(
                    id.version.isEmpty() ? fallback.id : id, type, classifier,
                    scope.isEmpty() ? fallback.scope : scope,
                    optional.isEmpty() ? fallback.optional : optional, merged
            );
        }
    }

    /**
     * Charges work to this scan before allocating additional graph entries.
     *
     * @param count number of entries to reserve
     * @throws IOException if the scan exceeds the work budget
     */
    private void reserve(int count) throws IOException {
        remainingEntries -= count;
        if (remainingEntries < 0)
            throw new IOException("Maven graph too large");
    }

    /**
     * Rejects links in any descriptor-controlled path component.
     *
     * @param base worktree or repository boundary
     * @param path normalized absolute candidate
     * @return whether the path can safely be inspected
     */
    private static boolean safe(Path base, Path path) {
        if (base == null || !path.isAbsolute() || !path.startsWith(base)
                || !path.equals(path.normalize()) || path.getNameCount() - base.getNameCount() > 64
                || UNSAFE.matcher(path.toString()).find() || Files.isSymbolicLink(base))
            return false;
        Path current = base;
        for (var part : base.relativize(path)) {
            current = current.resolve(part);
            if (Files.isSymbolicLink(current))
                return false;
        }
        try {
            // Windows junctions need not appear as symbolic links.
            return path.toRealPath().equals(base.toRealPath().resolve(base.relativize(path)));
        } catch (IOException inaccessible) {
            return false;
        }
    }

    /**
     * Reads only regular, bounded POMs and suppresses parser diagnostics containing file data.
     *
     * @param base authorized directory
     * @param path candidate POM
     * @return document element or null when absent, unsafe or invalid
     * @throws IOException if the request exceeds its file or byte limit
     */
    private Element read(Path base, Path path) throws IOException {
        if (!path.startsWith(base))
            return null;
        if (documents.containsKey(path))
            return documents.get(path);
        if (documents.size() >= 384 || remainingBytes <= 0)
            throw new IOException("Too many POMs");
        documents.put(path, null);
        if (!safe(base, path) || !Files.isRegularFile(path, NOFOLLOW_LINKS))
            return null;
        try (var input = Files.newInputStream(path, NOFOLLOW_LINKS)) {
            int limit = Math.min(remainingBytes, 512 * 1024);
            byte[] bytes = input.readNBytes(limit + 1);
            remainingBytes -= bytes.length;
            for (byte value : bytes) {
                if (value == '<')
                    remainingBytes -= 24;
            }
            if (bytes.length <= limit && remainingBytes >= 0) {
                var project = parser.parse(new ByteArrayInputStream(bytes)).getDocumentElement();
                if ("project".equals(project.getTagName())) {
                    documents.put(path, project);
                    return project;
                }
            }
        } catch (IOException | SAXException invalid) {
            // The caller knows whether this descriptor belongs to the selected graph.
            return null;
        }
        return null;
    }

    /**
     * Selects direct child elements without descending into plugin or profile configuration.
     *
     * @param parent enclosing element, possibly null
     * @param name required tag, or null for all properties
     * @return matching children in declaration order
     */
    private static List<Element> children(Element parent, String name) {
        if (parent == null)
            return List.of();
        var result = new ArrayList<Element>();
        for (var node = parent.getFirstChild(); node != null; node = node.getNextSibling()) {
            if (node instanceof Element element && (name == null
                    || name.equals(element.getTagName()))) {
                result.add(element);
            }
        }
        return result;
    }

    /**
     * Reads an optional singleton POM section.
     *
     * @param parent enclosing element, possibly null
     * @param name section tag
     * @return first matching child or null
     */
    private static Element child(Element parent, String name) {
        var matches = children(parent, name);
        return matches.isEmpty() ? null : matches.get(0);
    }

    /**
     * Reads a scalar without inventing a value for missing declarations.
     *
     * @param parent enclosing element
     * @param name field tag
     * @return trimmed text or the empty string
     */
    private static String text(Element parent, String name) {
        var field = child(parent, name);
        return field == null ? "" : field.getTextContent().strip();
    }

    /**
     * Interpolates only declared properties and bounds cyclic or expanding values.
     *
     * @param value raw POM text
     * @param properties effective declaration context
     * @return resolved text or an invalid coordinate marker for unsupported expressions
     */
    private static String expand(String value, Map<String, String> properties) {
        for (int step = 0; step < 32 && value.length() <= 1024; step++) {
            int start = value.indexOf("${");
            if (start < 0)
                return value;
            int end = value.indexOf('}', start);
            if (end < 0)
                break;
            String replacement = properties.get(value.substring(start + 2, end));
            if (replacement == null || replacement.length() > 1024)
                break;
            value = value.substring(0, start) + replacement + value.substring(end + 1);
        }
        return "?";
    }

    /**
     * Validates an exact repository component before any path resolution.
     *
     * @param part artifact, group, classifier or version
     * @return whether the component is safe and deterministic
     */
    private static boolean literal(String part) {
        return PART.matcher(part).matches() && !part.contains("..") && !part.endsWith(".")
                && !part.equals("LATEST") && !part.equals("RELEASE");
    }

    /**
     * Constructs a POM location from exact coordinates without listing cache directories.
     *
     * @param id requested group, artifact and version
     * @return local POM location or null for unsupported coordinates or absent cache
     */
    private Path cached(Gav id) {
        if (repository == null || !literal(id.group) || !literal(id.artifact)
                || !literal(id.version))
            return null;
        return repository.resolve(id.group.replace('.', '/')).resolve(id.artifact)
                .resolve(id.version).resolve(id.artifact + "-" + id.version + ".pom");
    }

    /**
     * Reads project coordinates, taking omitted group and version from the declared parent.
     *
     * @param element project, parent or dependency declaration
     * @param properties interpolation context
     * @return coordinates with declared properties expanded
     */
    private static Gav coordinates(Element element, Map<String, String> properties) {
        var parent = child(element, "parent");
        String group = text(element, "groupId");
        String version = text(element, "version");
        return new Gav(
                expand(group.isEmpty() ? text(parent, "groupId") : group, properties),
                expand(text(element, "artifactId"), properties),
                expand(version.isEmpty() ? text(parent, "version") : version, properties)
        );
    }

    /**
     * Adds raw properties so inherited expressions can be rebound by a child.
     *
     * @param pom declaring POM
     * @param properties destination for inherited and overridden declarations
     * @throws IOException if the property count exceeds the scan budget
     */
    private void inherit(Element pom, Map<String, String> properties) throws IOException {
        var entries = children(child(pom, "properties"), null);
        reserve(entries.size());
        for (var property : entries) {
            properties.put(property.getTagName(), property.getTextContent().strip());
        }
    }

    /**
     * Collects a parent chain using a matching local relative POM or an exact cache entry.
     * Repository POMs cannot nominate arbitrary relative files.
     *
     * @param path candidate descriptor
     * @param local whether the candidate belongs to the worktree
     * @return effective project or null if the POM cannot be read
     * @throws IOException if nesting or total work exceeds the scan budget
     */
    private Project load(Path path, boolean local) throws IOException {
        if (path == null)
            return null;
        var pom = read(local ? root : repository, path);
        if (pom == null)
            return null;
        if (resolving.size() >= 32 || !resolving.add(path)) {
            missing.add("acyclic Maven parents and imports");
            return null;
        }
        var lineage = new ArrayList<Element>();
        var properties = new HashMap<String, String>();
        var parent = child(pom, "parent");
        if (parent != null) {
            inherit(pom, properties);
            Gav expected = coordinates(parent, properties);
            Project inherited = null;
            String relative = child(parent, "relativePath") == null
                    ? "../pom.xml" : text(parent, "relativePath");
            if (local && relative.matches("[a-zA-Z0-9_./-]{1,512}") && !relative.startsWith("/")) {
                var candidate = path.getParent().resolve(relative).normalize();
                if (!candidate.endsWith("pom.xml"))
                    candidate = candidate.resolve("pom.xml");
                inherited = load(candidate, true);
                if (inherited != null && expected.version.equals("?")) {
                    // CI-friendly versions such as ${revision} may live only in the parent.
                    var combined = new HashMap<>(inherited.properties);
                    combined.putAll(properties);
                    expected = coordinates(parent, combined);
                }
            }
            if (inherited == null || !expected.equals(inherited.id)) {
                inherited = load(cached(expected), false);
            }
            if (inherited != null && expected.equals(inherited.id)) {
                lineage.addAll(inherited.lineage);
                properties.putAll(inherited.properties);
            } else {
                missing.add("parent POM");
            }
            properties.put("project.parent.groupId", expected.group);
            properties.put("project.parent.artifactId", expected.artifact);
            properties.put("project.parent.version", expected.version);
        }
        lineage.add(pom);
        inherit(pom, properties);
        Gav id = coordinates(pom, properties);
        for (String prefix : List.of("project.", "pom.")) {
            properties.put(prefix + "groupId", id.group);
            properties.put(prefix + "artifactId", id.artifact);
            properties.put(prefix + "version", id.version);
        }
        resolving.remove(path);
        return new Project(path, id, lineage, properties);
    }

    /**
     * Indexes declared modules below worktree aggregators without walking arbitrary directories.
     *
     * @param module directory of the current POM
     * @throws IOException if the reactor exceeds the file or work limits
     */
    private void index(Path module) throws IOException {
        var pending = new ArrayDeque<Path>();
        for (var current = module;
             current != null && current.startsWith(root); current = current.getParent()) {
            pending.add(current);
        }
        var seen = new HashSet<Path>();
        while (!pending.isEmpty()) {
            var directory = pending.remove();
            if (!seen.add(directory))
                continue;
            if (seen.size() > 128)
                throw new IOException("Too many reactor modules");
            var path = directory.resolve("pom.xml");
            var pom = read(root, path);
            if (pom == null)
                continue;
            var properties = new HashMap<String, String>();
            inherit(pom, properties);
            var id = coordinates(pom, properties);
            if (id.version.equals("?") || id.group.equals("?") || id.artifact.equals("?")) {
                var effective = load(path, true);
                if (effective != null)
                    id = effective.id;
            }
            modules.computeIfAbsent(id, ignored -> new ArrayList<>()).add(path);
            for (var entry : children(child(pom, "modules"), "module")) {
                if (pending.size() >= 128)
                    throw new IOException("Too many reactor modules");
                reserve(1);
                String name = expand(entry.getTextContent().strip(), properties);
                if (!name.matches("[A-Za-z0-9_./-]{1,512}") || name.startsWith("/")
                        || Arrays.asList(name.split("/")).contains("..")) {
                    missing.add("safe Maven module path");
                    continue;
                }
                // The bounded read validates the POM and its ancestors. An absent
                // test-only module is relevant only if selected by the dependency graph.
                pending.add(directory.resolve(name).normalize());
            }
        }
    }

    /**
     * Resolves a unique reactor project or a repository POM with matching coordinates.
     *
     * @param id selected coordinates
     * @param reason diagnostic for an absent POM
     * @return validated project or null for missing or ambiguous coordinates
     * @throws IOException if the scan budget is exhausted
     */
    private Project lookup(Gav id, String reason) throws IOException {
        var matches = modules.get(id);
        if (!literal(id.group) || !literal(id.artifact)
                || !literal(id.version) && !(id.version.isEmpty() && matches != null)) {
            missing.add("exact Maven dependency coordinates");
            return null;
        }
        if (matches != null && matches.size() != 1) {
            missing.add("unambiguous Maven module");
            return null;
        }
        var project = matches == null ? load(cached(id), false) : load(matches.get(0), true);
        if (project != null && project.id.equals(id))
            return project;
        missing.add(reason);
        return null;
    }

    /**
     * Reads compiler configuration after inheritance, giving release precedence.
     *
     * @param project current module
     * @param properties Sonar properties receiving supported levels
     */
    private void levels(Project project, Map<String, String> properties) {
        var options = new HashMap<String, String>();
        for (var pom : project.lineage) {
            var build = child(pom, "build");
            for (String section : List.of("pluginManagement", "plugins")) {
                var plugins = section.equals("plugins") ? child(build, section)
                        : child(child(build, section), "plugins");
                for (var plugin : children(plugins, "plugin")) {
                    if (!"maven-compiler-plugin".equals(text(plugin, "artifactId")))
                        continue;
                    for (String key : List.of("release", "source", "target")) {
                        String value = text(child(plugin, "configuration"), key);
                        if (!value.isEmpty())
                            options.put(key, value);
                    }
                }
            }
        }
        var values = project.properties;
        String release = options.getOrDefault("release", values.get("maven.compiler.release"));
        for (String key : List.of("source", "target")) {
            String value = options.getOrDefault(key, values.get("maven.compiler." + key));
            if (value == null && key.equals("source"))
                value = values.get("java.version");
            if (release != null)
                value = release;
            if (value == null)
                continue;
            String level = expand(value, values).replaceFirst("^1\\.", "");
            if (level.matches("[5-9]|1[0-9]|2[0-2]"))
                properties.put("sonar.java." + key, level);
            else
                missing.add("supported " + key + " level");
        }
    }

    /**
     * Parses a dependency and its branch-local exclusion list.
     *
     * @param entry declaration in dependencies or dependencyManagement
     * @param properties owning project's effective properties
     * @return dependency with explicit fields interpolated
     * @throws IOException if too many declarations are encountered
     */
    private Dependency dependency(
            Element entry,
            Map<String, String> properties
    ) throws IOException {
        var exclusions = new HashSet<String>();
        var entries = children(child(entry, "exclusions"), "exclusion");
        reserve(1 + entries.size());
        for (var item : entries) {
            exclusions.add(coordinates(item, properties).name());
        }
        String type = expand(text(entry, "type"), properties);
        return new Dependency(
                coordinates(entry, properties), type.isEmpty() ? "jar" : type,
                expand(text(entry, "classifier"), properties),
                expand(text(entry, "scope"), properties),
                expand(text(entry, "optional"), properties), exclusions
        );
    }

    /**
     * Merges managed coordinates with local declarations ahead of imported BOM defaults.
     *
     * @param project declaring project or imported BOM
     * @return management entries by group, artifact, type and classifier
     * @throws IOException if import traversal exceeds the scan budget
     */
    private Map<String, Dependency> managed(Project project) throws IOException {
        var previous = management.get(project.path);
        if (previous != null)
            return previous;
        if (resolving.size() >= 32 || !resolving.add(project.path)) {
            missing.add("acyclic Maven parents and imports");
            return Map.of();
        }
        var entries = new LinkedHashMap<String, Dependency>();
        var imports = new ArrayList<Gav>();
        for (var pom : project.lineage) {
            var group = child(child(pom, "dependencyManagement"), "dependencies");
            for (var element : children(group, "dependency")) {
                var entry = dependency(element, project.properties);
                if (entry.type.equals("pom") && entry.scope.equals("import"))
                    imports.add(entry.id);
                else
                    entries.put(entry.key(), entry);
            }
        }
        for (var id : imports) {
            var bom = lookup(id, "Maven BOM");
            if (bom == null)
                continue;
            var imported = managed(bom);
            reserve(imported.size());
            imported.forEach(entries::putIfAbsent);
        }
        resolving.remove(project.path);
        management.put(project.path, entries);
        return entries;
    }

    /**
     * Carries the exclusions of the nearest winning dependency path.
     *
     * @param key dependency management key, empty for the current module
     * @param project effective POM on this branch
     * @param exclusions inherited exclusions for descendants
     * @author refinex
     */
    private record Branch(String key, Project project, Set<String> exclusions) {
        /**
         * Checks exact and wildcard exclusions before any artifact lookup.
         *
         * @param candidate coordinates of a child
         * @return whether the child is absent on this branch
         */
        boolean excludes(Gav candidate) {
            return exclusions.contains(candidate.name()) || exclusions.contains("*:*")
                    || exclusions.contains(candidate.group + ":*")
                    || exclusions.contains("*:" + candidate.artifact);
        }
    }

    /**
     * Selects a compiled module output or the exact repository JAR named by its POM.
     *
     * @param project resolved dependency
     * @param classifier artifact variant, empty for the main JAR
     * @return validated classpath entry or null when the output is missing
     */
    private Path library(Project project, String classifier) {
        Path directory = project.path.getParent();
        if (modules.containsKey(project.id)) {
            var classes = directory.resolve("target/classes");
            if (classifier.isEmpty() && safe(root, classes) && Files.isDirectory(
                    classes,
                    NOFOLLOW_LINKS
            )) {
                return classes;
            }
            missing.add("dependency outputs");
        } else {
            String suffix = classifier.isEmpty() ? "" : "-" + classifier;
            Path jar = directory.resolve(
                    project.id.artifact + "-" + project.id.version + suffix + ".jar");
            if (safe(repository, jar) && Files.isRegularFile(jar, NOFOLLOW_LINKS)) {
                return jar;
            }
            missing.add("Maven dependency JAR");
        }
        return null;
    }

    /**
     * Defers diagnostics until it is known whether the dependency belongs on this classpath.
     *
     * @param problems diagnostics grouped by winning artifact
     * @param key current dependency key, empty for the project itself
     */
    private void defer(Map<String, Set<String>> problems, String key) {
        if (!missing.isEmpty()) {
            problems.computeIfAbsent(key, ignored -> new LinkedHashSet<>()).addAll(missing);
            missing.clear();
        }
    }

    /**
     * Propagates scopes over all references to each selected artifact. A shared compile
     * dependency remains visible when a nearer test dependency supplied its subtree.
     *
     * @param edges dependency declarations by owner
     * @param test whether to include test and runtime dependencies
     * @return dependency keys visible to this source set, including the root
     */
    private static Set<String> visible(Map<String, List<Dependency>> edges, boolean test) {
        var result = new LinkedHashSet<String>();
        var provided = new HashSet<String>();
        var direct = new HashSet<String>();
        var pending = new ArrayDeque<String>();
        pending.add("");
        result.add("");
        while (!pending.isEmpty()) {
            var owner = pending.remove();
            for (var dep : edges.getOrDefault(owner, List.of())) {
                String key = dep.key();
                if (owner.isEmpty())
                    direct.add(key);
                else if (direct.contains(key))
                    continue;
                if (!test && (dep.scope.equals("test")
                        || dep.scope.equals("runtime") && !provided.contains(owner)))
                    continue;
                boolean inherited = provided.contains(owner) || dep.scope.equals("provided");
                boolean added = result.add(key);
                boolean newlyProvided = inherited && provided.add(key);
                if (added || newlyProvided)
                    pending.add(key);
            }
        }
        return result;
    }

    /**
     * Mediates the full graph in breadth-first order before selecting the source set.
     * Root management overrides transitive versions but preserves explicit direct versions.
     *
     * @param project current module
     * @param test whether to include test and runtime dependencies
     * @param libraries accumulator for visible compiled outputs and JARs
     * @throws IOException if dependency traversal exceeds the scan budget
     */
    private void collect(Project project, boolean test, Set<String> libraries) throws IOException {
        var overrides = managed(project);
        var winners = new HashMap<String, Dependency>();
        var edges = new HashMap<String, List<Dependency>>();
        var projects = new HashMap<String, Project>();
        var problems = new HashMap<String, Set<String>>();
        var queue = new ArrayDeque<Branch>();
        queue.add(new Branch("", project, Set.of()));
        while (!queue.isEmpty()) {
            var branch = queue.remove();
            var owner = branch.project;
            var defaults = managed(owner);
            defer(problems, branch.key);
            var declarations = new LinkedHashMap<String, Dependency>();
            for (var pom : owner.lineage) {
                for (var element : children(child(pom, "dependencies"), "dependency")) {
                    var dep = dependency(element, owner.properties);
                    declarations.put(dep.key(), dep);
                }
            }
            for (var declaration : declarations.values()) {
                if (branch.excludes(declaration.id))
                    continue;
                var key = declaration.key();
                var dep = declaration.defaults(defaults.get(key));
                if (owner != project) {
                    if (dep.optional.equals("true") || dep.scope.equals("test")
                            || dep.scope.equals("provided"))
                        continue;
                    var override = overrides.get(key);
                    if (override != null)
                        dep = override.defaults(dep);
                }
                edges.computeIfAbsent(branch.key, ignored -> new ArrayList<>()).add(dep);
                // Even when both paths request the same version, the losing path must
                // not reintroduce a subtree excluded by the winner.
                if (winners.putIfAbsent(key, dep) != null)
                    continue;
                if (!Set.of("", "compile", "runtime", "provided", "test").contains(dep.scope)
                        || !Set.of("", "true", "false").contains(dep.optional)
                        || !Set.of("jar", "pom").contains(dep.type)
                        || !dep.classifier.isEmpty() && !literal(dep.classifier)) {
                    problems.put(key, Set.of("supported Maven dependency"));
                    continue;
                }
                if (dep.id.equals(project.id)) {
                    problems.put(key, Set.of("acyclic Maven dependencies"));
                    continue;
                }
                var child = lookup(dep.id, "Maven dependency POM");
                defer(problems, key);
                if (child == null)
                    continue;
                projects.put(key, child);
                reserve(branch.exclusions.size() + dep.exclusions.size());
                var exclusions = new HashSet<>(branch.exclusions);
                exclusions.addAll(dep.exclusions);
                queue.add(new Branch(key, child, exclusions));
            }
        }
        var visible = visible(edges, test);
        for (String key : visible)
            missing.addAll(problems.getOrDefault(key, Set.of()));

        // Maven emits the mediated tree in depth-first declaration order.
        var pending = new ArrayDeque<>(edges.getOrDefault("", List.of()));
        while (!pending.isEmpty()) {
            var dep = pending.remove();
            String key = dep.key();
            if (winners.get(key) != dep)
                continue;
            var child = projects.get(key);
            if (child != null && visible.contains(key) && !dep.type.equals("pom")) {
                var entry = library(child, dep.classifier);
                if (entry != null)
                    libraries.add(entry.toString());
            }
            var children = edges.getOrDefault(key, List.of());
            for (int index = children.size() - 1; index >= 0; index--) {
                pending.addFirst(children.get(index));
            }
        }
    }
}
