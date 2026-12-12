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

record JavaModel(Map<String, String> properties, String degraded) {
    private static final Set<String> MARKERS = Set.of("pom.xml", "build.gradle.kts", "build.gradle", ".classpath",
        ".settings/org.eclipse.jdt.core.prefs", "settings.gradle", "settings.gradle.kts");
    private static final List<String> MAIN = List.of("target/classes", "build/classes/java/main", "build/classes/kotlin/main");
    private static final List<String> TEST = List.of("target/test-classes", "build/classes/java/test", "build/classes/kotlin/test");

    static JavaModel resolve(Path root, Path path, boolean test, Map<String, String> settings) {
        var model = new Resolver(root, test);
        Path module = path.getParent();
        while (!module.equals(root) && !model.hasMarker(module)) module = module.getParent();
        model.discover(module);
        if (settings != null) {
            model.setLevel("source", settings.get("sonar.java.source"));
            model.setLevel("target", settings.get("sonar.java.target"));
        }
        return model.finish();
    }

    private static final class Resolver {
        final Path root;
        final boolean test;
        final Map<String, String> properties = new HashMap<>();
        final Set<String> outputs = new LinkedHashSet<>();
        final Set<String> testOutputs = new LinkedHashSet<>();
        final Set<String> libraries = new LinkedHashSet<>();
        final Set<String> missing = new LinkedHashSet<>();

        Resolver(Path root, boolean test) {
            this.root = root;
            this.test = test;
        }

        // Descriptor-controlled paths are read only inside the worktree. A link in a
        // parent component is just as significant as a link at the final component.
        boolean local(Path path) {
            if (!path.startsWith(root)) return false;
            Path current = root;
            for (Path part : root.relativize(path)) {
                current = current.resolve(part);
                if (Files.isSymbolicLink(current)) return false;
            }
            return true;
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

        void discover(Path module) {
            addDirectories(module, MAIN, outputs);
            if (test) addDirectories(module, TEST, testOutputs);
            try {
                var pom = xml(module.resolve("pom.xml"));
                if (pom != null) maven(module, pom);
                else {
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

        static String text(Element parent, String name) {
            Element element = child(parent, name);
            return element == null ? "" : element.getTextContent().strip();
        }

        static String coordinate(Element pom) {
            var group = text(pom, "groupId");
            if (group.isEmpty()) group = text(child(pom, "parent"), "groupId");
            return group + ":" + text(pom, "artifactId");
        }

        static String expand(Element props, String value) {
            if (value.startsWith("${") && value.endsWith("}")) return text(props, value.substring(2, value.length() - 1));
            return value;
        }

        void mavenLevels(Element pom) {
            var props = child(pom, "properties");
            setLevel("source", text(props, "java.version"));
            setLevel("source", expand(props, text(props, "maven.compiler.source")));
            setLevel("target", expand(props, text(props, "maven.compiler.target")));
            String release = text(props, "maven.compiler.release");
            for (var plugin : children(child(child(pom, "build"), "plugins"), "plugin")) {
                if (!text(plugin, "artifactId").equals("maven-compiler-plugin")) continue;
                var config = child(plugin, "configuration");
                setLevel("source", expand(props, text(config, "source")));
                setLevel("target", expand(props, text(config, "target")));
                if (!text(config, "release").isEmpty()) release = text(config, "release");
            }
            setLevel("source", expand(props, release));
            setLevel("target", expand(props, release));
        }

        void maven(Path module, Element pom) throws IOException, ParserConfigurationException, SAXException {
            var parent = child(pom, "parent");
            if (parent != null) {
                String relative = child(parent, "relativePath") == null ? "../pom.xml" : text(parent, "relativePath");
                Element inherited = null;
                if (relative.matches("[a-zA-Z0-9_./-]+") && !relative.startsWith("/")) {
                    Path candidate = module.resolve(relative).normalize();
                    if (!candidate.endsWith("pom.xml")) candidate = candidate.resolve("pom.xml");
                    inherited = xml(candidate);
                }
                if (inherited != null && coordinate(parent).equals(coordinate(inherited))) {
                    mavenLevels(inherited);
                    if (child(inherited, "dependencies") != null) missing.add("inherited dependencies");
                } else {
                    missing.add("parent POM");
                }
            }
            mavenLevels(pom);
            var needed = new HashSet<String>();
            for (var dep : children(child(pom, "dependencies"), "dependency")) {
                String scope = text(dep, "scope");
                if (!test && (scope.equals("test") || scope.equals("runtime"))) continue;
                needed.add(coordinate(dep));
            }
            if (needed.isEmpty() || module.equals(root)) {
                if (!needed.isEmpty()) missing.add("dependencies");
                return;
            }
            var aggregator = xml(root.resolve("pom.xml"));
            for (var entry : children(child(aggregator, "modules"), "module").stream().limit(64).toList()) {
                var name = entry.getTextContent().strip();
                if (!name.matches("[a-zA-Z0-9_.-]+(?:/[a-zA-Z0-9_.-]+)*")) continue;
                Path sibling = root.resolve(name).normalize();
                if (sibling.equals(module)) continue;
                var candidate = xml(sibling.resolve("pom.xml"));
                if (candidate != null && needed.remove(coordinate(candidate))) dependency(sibling);
                if (needed.isEmpty()) break;
            }
            if (!needed.isEmpty()) missing.add("dependencies");
        }

        void gradle(String script) {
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
            while (project.find()) {
                if (test || !project.group(1).startsWith("test")) dependency(root.resolve(project.group(2).replace(':', '/')).normalize());
            }
            if (script.contains("dependencies")) missing.add("complete Gradle classpath");
        }

        void eclipse(Path module, Element classpath) {
            for (var entry : children(classpath, "classpathentry").stream().limit(512).toList()) {
                String path = entry.getAttribute("path");
                boolean testOnly = children(child(entry, "attributes"), "attribute").stream()
                    .anyMatch(attribute -> attribute.getAttribute("name").equals("test")
                        && attribute.getAttribute("value").equals("true"));
                if (!test && testOnly) continue;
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

        JavaModel finish() {
            String source = properties.get("sonar.java.source");
            if (source == null) missing.add("source level");
            else if (!source.equals(Integer.toString(Runtime.version().feature()))) missing.add("matching JDK " + source);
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
