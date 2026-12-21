import java.io.*;
import java.nio.file.*;
import java.util.*;
import java.util.regex.Pattern;
import javax.xml.XMLConstants;
import javax.xml.parsers.DocumentBuilderFactory;
import javax.xml.parsers.ParserConfigurationException;
import org.w3c.dom.Element;
import org.xml.sax.SAXException;

import static java.nio.charset.StandardCharsets.UTF_8;
import static java.nio.file.LinkOption.NOFOLLOW_LINKS;

/**
 * Captures a single file's compiler settings without loading project code.
 *
 * @param properties validated analysis properties, excluding host discovery hints
 * @param degraded missing context, or null when no known gaps remain
 * @author refinex
 */
record JavaModel(Map<String, String> properties, String degraded) {
    private static final Set<String> MARKERS = Set.of("pom.xml", "build.gradle.kts", "build.gradle", ".classpath",
        ".settings/org.eclipse.jdt.core.prefs", "settings.gradle", "settings.gradle.kts");
    private static final List<String> MAIN = List.of("target/classes", "build/classes/java/main", "build/classes/kotlin/main");
    private static final List<String> TEST = List.of("target/test-classes", "build/classes/java/test", "build/classes/kotlin/test");

    /**
     * Selects the nearest module and matches its language level to a host-provided JDK.
     *
     * @param root trusted worktree root
     * @param path absolute source path inside the root
     * @param test whether the source belongs to the test classpath
     * @param settings optional host paths and compiler overrides
     * @return isolated snapshot for this file
     */
    static JavaModel resolve(Path root, Path path, boolean test, Map<String, String> settings) {
        var model = new Resolver(root, test, settings == null ? Map.of() : settings);
        Path module = path.getParent();
        while (!module.equals(root) && !model.hasMarker(module)) module = module.getParent();
        model.discover(module);
        if (settings != null) {
            model.setLevel("source", settings.get("sonar.java.source"));
            model.setLevel("target", settings.get("sonar.java.target"));
        }
        return model.finish();
    }

    /**
     * Accumulates only the outputs and dependencies applicable to the current source set.
     *
     * @author refinex
     */
    private static final class Resolver {
        /**
         * Supplied by the host independently of the project's build files.
         */
        private final Map<String, String> settings;

        final Path root;
        final boolean test;
        final Map<String, String> properties = new HashMap<>();
        final Set<String> outputs = new LinkedHashSet<>();
        final Set<String> testOutputs = new LinkedHashSet<>();
        final Set<String> libraries = new LinkedHashSet<>();
        final Set<String> missing = new LinkedHashSet<>();

        /**
         * Starts an independent resolution so a rebuild can repair missing artifacts.
         *
         * @param root trusted project boundary
         * @param test whether test-scoped dependencies are visible
         * @param settings non-null host hints for this scan
         */
        Resolver(Path root, boolean test, Map<String, String> settings) {
            this.settings = settings;
            this.root = root;
            this.test = test;
        }

        /**
         * Checks descriptor-controlled paths against both symbolic links and directory junctions.
         *
         * @param path normalized project entry
         * @return true only for an existing entry reached entirely inside the worktree
         */
        boolean local(Path path) {
            if (!path.startsWith(root) || path.getNameCount() - root.getNameCount() > 128)
                return false;
            Path current = root;
            for (Path part : root.relativize(path)) {
                current = current.resolve(part);
                if (Files.isSymbolicLink(current)) return false;
            }
            if (!Files.exists(path, NOFOLLOW_LINKS))
                return false;
            try {
                return path.toRealPath().equals(root.toRealPath().resolve(root.relativize(path)));
            } catch (IOException inaccessible) {
                return false;
            }
        }

        boolean hasMarker(Path directory) {
            return MARKERS.stream().map(directory::resolve)
                .anyMatch(path -> local(path) && Files.isRegularFile(path, NOFOLLOW_LINKS));
        }

        byte[] read(Path path) throws IOException {
            if (!local(path) || !Files.isRegularFile(path, NOFOLLOW_LINKS)) return null;
            try (var input = Files.newInputStream(path, NOFOLLOW_LINKS)) {
                var data = input.readNBytes(512 * 1024 + 1);
                if (data.length > 512 * 1024) throw new IOException("Project descriptor too large");
                return data;
            }
        }

        Element xml(Path path) throws IOException, ParserConfigurationException, SAXException {
            byte[] data = read(path);
            if (data == null) return null;
            var factory = DocumentBuilderFactory.newDefaultInstance();
            factory.setFeature("http://apache.org/xml/features/disallow-doctype-decl", true);
            factory.setAttribute(XMLConstants.ACCESS_EXTERNAL_DTD, "");
            factory.setAttribute(XMLConstants.ACCESS_EXTERNAL_SCHEMA, "");
            factory.setExpandEntityReferences(false);
            return factory.newDocumentBuilder().parse(new ByteArrayInputStream(data)).getDocumentElement();
        }

        /**
         * Returns only host-selected roots, never paths supplied by a build descriptor.
         *
         * @param key internal property naming a repository, cache or project JDK
         * @return normalized local directory or null for unavailable or ambiguous roots
         */
        private Path hostDirectory(String key) {
            String value = settings.get(key);
            if (value == null || value.matches("(?s).*[,*?\"\\p{Cntrl}].*"))
                return null;
            try {
                Path path = Path.of(value).normalize();
                if (path.isAbsolute() && Files.isDirectory(path, NOFOLLOW_LINKS)
                        && path.toRealPath().equals(path))
                    return path;
            } catch (IOException | InvalidPathException inaccessible) {
                return null;
            }
            return null;
        }

        /**
         * Collects existing outputs, compiler settings and dependencies in source-set order.
         *
         * @param module nearest directory with a recognized build descriptor
         */
        void discover(Path module) {
            addDirectories(module, MAIN, outputs);
            if (test) addDirectories(module, TEST, testOutputs);
            try {
                if (Files.exists(module.resolve("pom.xml"), NOFOLLOW_LINKS)) {
                    MavenModel.resolve(
                            root, module, test, hostDirectory("luma.maven.repository"),
                            properties, libraries, missing
                    );
                } else {
                    for (String file : List.of("build.gradle.kts", "build.gradle")) {
                        var script = read(module.resolve(file));
                        if (script != null) {
                            gradle(new String(script, UTF_8));
                            break;
                        }
                    }
                }
                var classpath = xml(module.resolve(".classpath"));
                if (classpath != null) eclipse(module, classpath);
                var preferences = read(module.resolve(".settings/org.eclipse.jdt.core.prefs"));
                if (preferences != null) {
                    var options = new Properties();
                    options.load(new ByteArrayInputStream(preferences));
                    setLevel("source", options.getProperty("org.eclipse.jdt.core.compiler.source"));
                    setLevel("target", options.getProperty("org.eclipse.jdt.core.compiler.codegen.targetPlatform"));
                }
            } catch (IOException | SAXException | ParserConfigurationException | IllegalArgumentException malformed) {
                missing.add("project metadata");
            }
        }

        void setLevel(String key, String value) {
            if (value == null || value.isBlank()) return;
            value = value.replaceFirst("^1\\.", "");
            if (value.matches("[5-9]|1[0-9]|2[0-2]")) properties.put("sonar.java." + key, value);
            else missing.add("supported " + key + " level");
        }

        void addDirectories(Path module, List<String> directories, Set<String> target) {
            for (String directory : directories) addPath(module.resolve(directory), target, false);
        }

        boolean addPath(Path path, Set<String> target, boolean allowJar) {
            path = path.normalize();
            if (path.toString().matches("(?s).*[,*?\\r\\n\"].*") || !local(path)) return false;
            if (!Files.isDirectory(path, NOFOLLOW_LINKS)
                && !(allowJar && path.toString().endsWith(".jar") && Files.isRegularFile(path, NOFOLLOW_LINKS))) return false;
            target.add(path.toString());
            return true;
        }

        void dependency(Path module) {
            int before = libraries.size();
            addDirectories(module, MAIN, libraries);
            if (before == libraries.size()) missing.add("dependency outputs");
        }

        static List<Element> children(Element parent, String name) {
            if (parent == null) return List.of();
            var children = new ArrayList<Element>();
            for (var element = parent.getFirstChild(); element != null; element = element.getNextSibling()) {
                if (element instanceof Element child && child.getTagName().equals(name)) children.add(child);
            }
            return children;
        }

        static Element child(Element parent, String name) {
            return children(parent, name).stream().findFirst().orElse(null);
        }

        /**
         * Looks up a single literal Gradle dependency without guessing between cached variants.
         * Gradle stores a checksum directory between the version and the artifact name.
         *
         * @param cache host-provided files-2.1 root
         * @param group exact Maven group
         * @param artifact literal module name
         * @param version fixed release identifier
         * @return unique binary jar or null if resolution is unsafe or incomplete
         * @throws IOException if the cache cannot be enumerated
         */
        private Path cachedJar(Path cache, String group, String artifact, String version)
                throws IOException {
            Path directory = cache;
            for (String part : List.of(group, artifact, version)) {
                if (!part.matches("[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}"))
                    return null;
                directory = directory.resolve(part);
                if (!Files.isDirectory(directory, NOFOLLOW_LINKS))
                    return null;
            }
            if (!directory.toRealPath().equals(directory))
                return null;
            Path result = null;
            int visited = 0;
            try (var entries = Files.newDirectoryStream(directory)) {
                for (var entry : entries) {
                    if (++visited > 64)
                        return null;
                    if (!entry.getFileName().toString().matches("[0-9a-f]{40}")
                            || !Files.isDirectory(entry, NOFOLLOW_LINKS))
                        continue;
                    var jar = entry.resolve(artifact + "-" + version + ".jar");
                    if (!Files.isRegularFile(jar, NOFOLLOW_LINKS))
                        continue;
                    if (result != null || !jar.toRealPath().equals(jar))
                        return null;
                    result = jar;
                }
            } catch (DirectoryIteratorException failure) {
                throw failure.getCause();
            }
            return result;
        }

        /**
         * Resolves static project and external dependencies while leaving dynamic and transitive
         * Gradle configuration explicitly incomplete.
         *
         * @param script bounded Gradle source, never executed
         * @throws IOException if a local dependency cache becomes inaccessible
         */
        void gradle(String script) throws IOException {
            // Match only literal versions. Never evaluate build scripts or expand expressions.
            var level = Pattern.compile("(?m)^\\h*(sourceCompatibility|targetCompatibility|languageVersion|options\\.release)"
                + "\\h*(?:=|\\.set\\(|\\h)\\h*(?:JavaVersion\\.VERSION_|JavaLanguageVersion\\.of\\()?['\"]?"
                + "(?:1[._])?([0-9]{1,2})['\"]?\\)*\\h*;?\\h*(?://.*)?$").matcher(script);
            while (level.find()) {
                if (!level.group(1).equals("targetCompatibility")) setLevel("source", level.group(2));
                if (!level.group(1).equals("sourceCompatibility")) setLevel("target", level.group(2));
            }
            var project = Pattern.compile("(?m)^\\h*(implementation|api|compileOnly|testImplementation|testCompileOnly)"
                + "\\h*\\(?\\h*project\\(\\h*['\"]:([A-Za-z0-9_.:-]+)['\"]").matcher(script);
            int remainingProjects = 256;
            while (project.find() && remainingProjects-- > 0) {
                if (!test && project.group(1).startsWith("test"))
                    continue;
                String name = project.group(2);
                if (name.length() > 512 || !name.matches(
                        "[A-Za-z0-9_-][A-Za-z0-9_.-]*(?::[A-Za-z0-9_-][A-Za-z0-9_.-]*){0,31}")) {
                    missing.add("Gradle project path");
                    continue;
                }
                dependency(root.resolve(name.replace(':', '/')));
            }
            if (script.contains("dependencies")) missing.add("complete Gradle classpath");
            Path cache = hostDirectory("luma.gradle.cache");
            if (cache == null)
                return;
            var external = Pattern.compile(
                    "(?m)^\\h*(implementation|api|compileOnly|testImplementation|testCompileOnly)"
                            + "\\h*\\(?\\h*['\"]([^:'\"\\s]+):([^:'\"\\s]+):([^:'\"\\s]+)['\"]"
                            + "\\h*\\)?\\h*;?\\h*(?://.*)?$").matcher(script);
            int remaining = 256;
            while (external.find() && remaining-- > 0) {
                if (!test && external.group(1).startsWith("test"))
                    continue;
                Path jar = cachedJar(
                        cache,
                        external.group(2),
                        external.group(3),
                        external.group(4)
                );
                if (jar != null)
                    libraries.add(jar.toString());
            }
        }

        /**
         * Applies literal Eclipse classpath entries while keeping test-only libraries separate.
         *
         * @param module module containing the descriptor
         * @param classpath root element of the local Eclipse descriptor
         */
        void eclipse(Path module, Element classpath) {
            for (var entry : children(classpath, "classpathentry").stream().limit(512).toList()) {
                String path = entry.getAttribute("path");
                boolean testOnly = children(child(entry, "attributes"), "attribute").stream()
                    .anyMatch(attribute -> attribute.getAttribute("name").equals("test")
                        && attribute.getAttribute("value").equals("true"));
                if (!test && testOnly) continue;
                if (path.length() > 2048) {
                    missing.add("classpath entries");
                    continue;
                }
                switch (entry.getAttribute("kind")) {
                    case "output", "lib" -> {
                        boolean library = entry.getAttribute("kind").equals("lib");
                        if (path.isBlank() || path.startsWith("/") || path.contains("\\") || path.contains(":")
                            || !addPath(module.resolve(path), library ? libraries : outputs, library)) missing.add("classpath entries");
                    }
                    case "src" -> {
                        if (path.matches("/[A-Za-z0-9_-]+")) dependency(root.resolve(path.substring(1)));
                    }
                    case "con" -> {
                        if (!path.startsWith("org.eclipse.jdt.launching.JRE_CONTAINER")) missing.add("classpath containers");
                    }
                    default -> missing.add("classpath entries");
                }
            }
        }

        /**
         * Verifies the actual release and platform classes before selecting an API surface.
         * A launcher alone, or an arbitrary JDK with a mismatched label, is insufficient.
         *
         * @param source normalized source level declared by the module
         * @return whether a matching external JDK was supplied to SonarJava
         */
        private boolean useProjectJdk(String source) {
            Path home = hostDirectory("luma.jdk." + source);
            if (home == null)
                return false;
            Path release = home.resolve("release");
            Path platform = home.resolve(source.equals("8") ? "jre/lib/rt.jar" : "lib/modules");
            try {
                if (!Files.isRegularFile(release, NOFOLLOW_LINKS)
                        || !Files.isRegularFile(platform, NOFOLLOW_LINKS)
                        || !platform.toRealPath().equals(platform)
                        || Files.size(release) > 65536)
                    return false;
                var metadata = new Properties();
                try (var input = Files.newInputStream(release, NOFOLLOW_LINKS)) {
                    metadata.load(input);
                }
                String version = metadata.getProperty("JAVA_VERSION", "").replace("\"", "")
                        .replaceFirst("^1\\.", "");
                if (!version.split("[.+-]", 2)[0].equals(source))
                    return false;
                properties.put("sonar.java.jdkHome", home.toString());
                return true;
            } catch (IOException | IllegalArgumentException inaccessible) {
                return false;
            }
        }

        /**
         * Publishes only the classpath for the requested source set. Missing compiler information
         * stays visible even if syntax-only rules produce findings.
         *
         * @return properties for one analysis and a summary of unresolved inputs
         */
        JavaModel finish() {
            String source = properties.get("sonar.java.source");
            if (source == null) {
                missing.add("source level");
            } else if (!useProjectJdk(source)
                    && !source.equals(Integer.toString(Runtime.version().feature()))) {
                missing.add("matching JDK " + source);
            }
            if (outputs.isEmpty()) missing.add("compiled classes");
            else properties.put("sonar.java.binaries", String.join(",", outputs));
            if (test) {
                if (testOutputs.isEmpty()) missing.add("compiled test classes");
                else properties.put("sonar.java.test.binaries", String.join(",", testOutputs));
                libraries.addAll(outputs);
            }
            if (!libraries.isEmpty()) {
                properties.put(test ? "sonar.java.test.libraries" : "sonar.java.libraries", String.join(",", libraries));
            }
            return new JavaModel(properties, missing.isEmpty() ? null : "Java context missing " + String.join(", ", missing));
        }
    }
}
