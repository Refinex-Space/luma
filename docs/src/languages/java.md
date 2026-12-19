---
title: Java
description: "Configure Java language support in Luma, including language servers, formatting, and debugging."
---

# Java

Luma uses these components for Java.

- Zed Java: [zed-extensions/java](https://github.com/zed-extensions/java)
- Tree-sitter: [tree-sitter/tree-sitter-java](https://github.com/tree-sitter/tree-sitter-java)
- Language Server: [eclipse-jdtls/eclipse.jdt.ls](https://github.com/eclipse-jdtls/eclipse.jdt.ls)

## Java runtimes

Desktop packages include JDK 25 for the Eclipse Java language server (JDT LS).
Keep the JDK required by your application installed. You can open a Java 8
project without changing your shell's `JAVA_HOME`. Local Code Quality runs
separately on its own Java 21 runtime.

Install the Java extension, then open the folder with the top-level
`pom.xml` or `settings.gradle`. Luma detects installed JDKs in standard
system locations, `~/.jdks`, SDKMAN, asdf and mise, and from host variables
such as `JAVA_HOME`, `JAVA_8_HOME` and `JAVA_17_HOME`. It maps their versions
to JDT LS project runtimes. Your build still uses its own toolchain.

For a JDK in a custom location, set the project runtime once in **user**
settings. Both JDT LS and Code Quality can then find it. Use the JDK home
containing `bin/java` and `bin/javac` (usually `Contents/Home` on macOS).

```json [settings]
{
  "lsp": {
    "jdtls": {
      "initialization_options": {
        "settings": {
          "java": {
            "configuration": {
              "runtimes": [
                { "name": "JavaSE-1.8", "path": "/path/to/jdk8" },
                { "name": "JavaSE-17", "path": "/path/to/jdk17" }
              ]
            }
          }
        }
      }
    }
  }
}
```

## Extension Install

You can install by opening {#action zed::Extensions}({#kb zed::Extensions}) and searching for `java`.

## Quick start and configuration

The Java extension may download JDT LS and its support tools on first use.
Luma selects a complete JDK 25 from the user-level
`lsp.jdtls.settings.java_home`, the desktop package, then installed JDKs.
A worktree cannot override the launch JDK with `java_home`. For source builds,
[prepare the runtime](../development/code-quality-bundle.md#prepare) or install
JDK 25. If startup fails, check that your custom launcher honors `JAVA_HOME`
and does not hard-code a different Java executable.

- You can provide a **custom launch script for JDTLS**, by adding an executable named `jdtls` (or `jdtls.bat` on Windows) to your `$PATH` environment variable. If this is present, the extension will skip downloading and launching a managed instance and use the one from the environment.

- To support [Lombok](https://projectlombok.org/), the lombok-jar must be downloaded and registered as a Java-Agent when launching JDTLS. By default the extension automatically takes care of that, but in case you don't want that you can set the `lombok_support` configuration-option to `false`.

To override the bundled JDK, use these user settings.

```jsonc
{
  "lsp": {
    "jdtls": {
      "settings": {
        "java_home": "/path/to/your/JDK25",
        "lombok_support": true,
      },
    },
  },
}
```

## Debugging

Debug support is enabled via our [Fork of Java Debug](https://github.com/zed-industries/java-debug), which the extension will automatically download and start for you. Please refer to the [Debugger Documentation](https://zed.dev/docs/debugger#getting-started) for general information about how debugging works in Zed.

To get started with Java, click the `edit debug.json` button in the Debug menu, and replace the contents of the file with the following:

```jsonc
[
  {
    "adapter": "Java",
    "request": "launch",
    "label": "Launch Debugger",
    // if your project has multiple entry points, specify the one to use:
    // "mainClass": "com.myorganization.myproject.MyMainClass",
    //
    // this effectively sets a breakpoint at your program entry:
    "stopOnEntry": true,
    // the working directory for the debug process
    "cwd": "$ZED_WORKTREE_ROOT",
  },
]
```

You should then be able to start a new Debug Session with the "Launch Debugger" scenario from the debug menu.

## Launch Scripts (aka Tasks) in Windows

This extension provides tasks for running your application and tests from within Zed via little play buttons next to tests/entry points. However, due to current limitations of Zed's extension interface, we can not provide scripts that will work across Maven and Gradle on both Windows and Unix-compatible systems, so out of the box the launch scripts only work on Mac and Linux.

There is a fairly straightforward fix that you can apply to make it work on Windows by supplying your own task scripts. Please see [this Issue](https://github.com/zed-extensions/java/issues/94) for information on how to do that and read the [Tasks section in Zed's documentation](https://zed.dev/docs/tasks) for more information.

## Advanced Configuration/JDTLS initialization Options

JDTLS provides many configuration options that can be passed via the `initialize` LSP-request. The extension will pass the JSON-object from `lsp.jdtls.initialization_options` in your settings on to JDTLS. Please refer to the [JDTLS Configuration Wiki Page](https://github.com/eclipse-jdtls/eclipse.jdt.ls/wiki/Running-the-JAVA-LS-server-from-the-command-line#initialize-request) for the available options and values. Below is an example `settings.json` that would pass on the example configuration from the above wiki page to JDTLS:

```jsonc
{
  "lsp": {
    "jdtls": {
      "initialization_options": {
        "bundles": [],
        // use this if your zed project root folder is not the same as the java project root:
        "workspaceFolders": ["file:///home/snjeza/Project"],
        "settings": {
          "java": {
            "errors": {
              "incompleteClasspath": {
                "severity": "warning",
              },
            },
            "configuration": {
              "updateBuildConfiguration": "interactive",
              "maven": {
                "userSettings": null,
              },
            },
            "import": {
              "gradle": {
                "enabled": true,
              },
              "maven": {
                "enabled": true,
              },
              "exclusions": [
                "**/node_modules/**",
                "**/.metadata/**",
                "**/archetype-resources/**",
                "**/META-INF/maven/**",
                "/**/test/**",
              ],
            },
            "referencesCodeLens": {
              "enabled": false,
            },
            "signatureHelp": {
              "enabled": false,
            },
            "implementationCodeLens": "all",
            "format": {
              "enabled": true,
            },
            "saveActions": {
              "organizeImports": false,
            },
            "contentProvider": {
              "preferred": null,
            },
            "autobuild": {
              "enabled": false,
            },
            "completion": {
              "favoriteStaticMembers": [
                "org.junit.Assert.*",
                "org.junit.Assume.*",
                "org.junit.jupiter.api.Assertions.*",
                "org.junit.jupiter.api.Assumptions.*",
                "org.junit.jupiter.api.DynamicContainer.*",
                "org.junit.jupiter.api.DynamicTest.*",
              ],
              "importOrder": ["java", "javax", "com", "org"],
            },
          },
        },
      },
    },
  },
}
```

## See also

[Zed Java Repo](https://github.com/zed-extensions/java)
[Eclipse JDTLS Repo](https://github.com/eclipse-jdtls/eclipse.jdt.ls)
