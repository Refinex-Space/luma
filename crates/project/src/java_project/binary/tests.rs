use super::declaration;

#[derive(Default)]
struct Fixture {
    pool: Vec<u8>,
    entries: u16,
    fields: Vec<Vec<u8>>,
    methods: Vec<Vec<u8>>,
    attributes: Vec<Vec<u8>>,
    interfaces: Vec<u16>,
}

impl Fixture {
    fn utf(&mut self, bytes: &[u8]) -> u16 {
        self.pool.push(1);
        self.pool.extend((bytes.len() as u16).to_be_bytes());
        self.pool.extend(bytes);
        self.entries += 1;
        self.entries
    }

    fn class(&mut self, name: &[u8]) -> u16 {
        let index = self.utf(name);
        self.pool.push(7);
        self.pool.extend(index.to_be_bytes());
        self.entries += 1;
        self.entries
    }

    fn attribute(&mut self, name: &str, contents: &[u8]) -> Vec<u8> {
        let mut bytes = self.utf(name.as_bytes()).to_be_bytes().to_vec();
        bytes.extend((contents.len() as u32).to_be_bytes());
        bytes.extend(contents);
        bytes
    }

    fn signature(&mut self, signature: &str) -> Vec<u8> {
        let index = self.utf(signature.as_bytes());
        self.attribute("Signature", &index.to_be_bytes())
    }

    fn member(&mut self, flags: u16, name: &str, descriptor: &str, attributes: Vec<Vec<u8>>) {
        let mut bytes = flags.to_be_bytes().to_vec();
        bytes.extend(self.utf(name.as_bytes()).to_be_bytes());
        bytes.extend(self.utf(descriptor.as_bytes()).to_be_bytes());
        bytes.extend((attributes.len() as u16).to_be_bytes());
        bytes.extend(attributes.concat());
        if descriptor.starts_with('(') {
            self.methods.push(bytes);
        } else {
            self.fields.push(bytes);
        }
    }

    fn build(mut self, flags: u16, name: &[u8], parent: &str) -> Vec<u8> {
        let class = self.class(name);
        self.build_class(flags, class, parent)
    }

    fn build_class(mut self, flags: u16, class: u16, parent: &str) -> Vec<u8> {
        let parent = if parent.is_empty() {
            0
        } else {
            self.class(parent.as_bytes())
        };
        let mut bytes = vec![0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 61];
        bytes.extend((self.entries + 1).to_be_bytes());
        bytes.extend(self.pool);
        for value in [flags, class, parent, self.interfaces.len() as u16] {
            bytes.extend(value.to_be_bytes());
        }
        for interface in self.interfaces {
            bytes.extend(interface.to_be_bytes());
        }
        for group in [self.fields, self.methods, self.attributes] {
            bytes.extend((group.len() as u16).to_be_bytes());
            bytes.extend(group.concat());
        }
        bytes
    }

    fn simple(self) -> Vec<u8> {
        self.build(0x21, b"test/Box", "java/lang/Object")
    }
}

pub(crate) fn test_class(name: &str) -> Vec<u8> {
    Fixture::default().build(0x21, name.as_bytes(), "java/lang/Object")
}

fn descriptor(name: &str, tag: u8) -> Fixture {
    let mut file = Fixture::default();
    let index = file.utf(name.as_bytes());
    file.pool.push(tag);
    file.pool.extend(index.to_be_bytes());
    file.entries += 1;
    let mut contents = file.entries.to_be_bytes().to_vec();
    contents.extend([0u8; 14]);
    let attribute = file.attribute("Module", &contents);
    file.attributes.push(attribute);
    file
}

pub(crate) fn test_module(name: &str) -> Vec<u8> {
    descriptor(name, 19).build(super::MODULE, b"module-info", "")
}

#[test]
fn reads_only_an_unambiguous_module_descriptor_and_module_constant() -> anyhow::Result<()> {
    let valid = test_module("com.example.app");
    assert_eq!(super::module_name(&valid)?, "com.example.app");
    let mut duplicate = descriptor("one", 19);
    duplicate.attributes.extend(duplicate.attributes.clone());
    for invalid in [
        test_class("p/App"),
        test_module("invalid/module"),
        test_module("empty..part"),
        descriptor("one", 7).build(super::MODULE, b"module-info", ""),
        descriptor("one", 19).build(super::MODULE, b"p/App", ""),
        descriptor("one", 19).build(super::MODULE, b"module-info", "java/lang/Object"),
        duplicate.build(super::MODULE, b"module-info", ""),
        Fixture::default().build(super::MODULE, b"module-info", ""),
    ] {
        assert!(super::module_name(&invalid).is_err());
    }
    for length in 0..valid.len() {
        assert!(super::module_name(&valid[..length]).is_err());
    }
    Ok(())
}

#[test]
fn checks_binary_identity_without_rendering_generic_signatures() -> anyhow::Result<()> {
    let mut file = Fixture::default();
    let signature = file.signature("unrenderable");
    file.attributes.push(signature);
    let bytes = file.simple();
    assert!(declaration(&bytes, "test/Box").is_err());
    super::verify_name(&bytes, "test/Box")?;
    assert!(super::verify_name(&bytes, "other/Box").is_err());
    assert!(super::verify_name(&bytes[..bytes.len() - 1], "test/Box").is_err());
    Ok(())
}

#[test]
fn preserves_utf8_ranges_including_constructors_and_overloads() -> anyhow::Result<()> {
    let mut file = Fixture::default();
    // A supplementary letter occupies two modified UTF-8 surrogate triples in a class file.
    let name = "示例/数据𐐀";
    let mut encoded = "示例/数据".as_bytes().to_vec();
    encoded.extend([0xed, 0xa0, 0x81, 0xed, 0xb0, 0x80]);
    let interface = file.class(b"java/io/Serializable");
    file.interfaces.push(interface);
    file.member(0x12, "标记", "Z", vec![]);
    file.member(1, "<init>", "()V", vec![]);
    file.member(1, "<init>", "(J)V", vec![]);
    file.member(1, "获取", "(I)Ljava/lang/String;", vec![]);
    file.member(1, "获取", "([B[[CFDS)J", vec![]);
    let result = declaration(&file.build(0x21, &encoded, "base/Parent"), name)?;
    assert!(result.text.starts_with(
        "package 示例;\n\npublic class 数据𐐀 extends base.Parent implements java.io.Serializable {"
    ));
    assert!(result.text.contains("private final boolean 标记;"));
    assert!(result.text.contains("public 数据𐐀(long arg0);"));
    assert!(
        result
            .text
            .contains("public java.lang.String 获取(int arg0);")
    );
    assert!(result.text.contains(
        "public long 获取(byte[] arg0, char[][] arg1, float arg2, double arg3, short arg4);"
    ));
    assert_eq!(result.text.get(result.name), Some("数据𐐀"));
    assert_eq!(result.members.len(), 3);
    for (name, count) in [("数据𐐀", 2), ("标记", 1), ("获取", 2)] {
        let ranges = result.members.get(name).expect("member");
        assert_eq!(ranges.len(), count);
        for range in ranges {
            assert_eq!(result.text.get(range.clone()), Some(name));
        }
    }
    Ok(())
}

#[test]
fn presents_signatures_bounds_varargs_parameter_names_and_throws() -> anyhow::Result<()> {
    let mut file = Fixture::default();
    let interface = file.class(b"java/lang/Comparable");
    file.interfaces.push(interface);
    let signature = file.signature("<T:Ljava/lang/Number;:Ljava/io/Serializable;>Ljava/lang/Object;Ljava/lang/Comparable<TT;>;");
    file.attributes.push(signature);
    let signature = file.signature("Ljava/util/Map<TT;Ljava/util/List<+Ljava/lang/String;>;>;");
    file.member(2, "items", "Ljava/util/Map;", vec![signature]);
    let signature = file.signature(
        "<E:Ljava/lang/Exception;>(Ljava/util/List<-TT;>;[TT;)Ltest/Outer<TT;>.Inner<*>;^TE;",
    );
    let value = file.utf(b"values").to_be_bytes();
    let parameters = file.attribute(
        "MethodParameters",
        &[&[2, 0, 0, 0, 0][..], &value, &[0, 0]].concat(),
    );
    file.member(
        0x81,
        "add",
        "(Ljava/util/List;[Ljava/lang/Number;)Ltest/Outer$Inner;",
        vec![signature, parameters],
    );
    let exception = file.class(b"java/io/IOException").to_be_bytes();
    let exceptions = file.attribute("Exceptions", &[&[0, 1][..], &exception].concat());
    file.member(1, "read", "()V", vec![exceptions]);
    let result = declaration(&file.simple(), "test/Box")?;
    assert!(result.text.contains("class Box<T extends java.lang.Number & java.io.Serializable> implements java.lang.Comparable<T>"));
    assert!(
        result.text.contains(
            "private java.util.Map<T, java.util.List<? extends java.lang.String>> items;"
        )
    );
    assert!(result.text.contains("public <E extends java.lang.Exception> test.Outer<T>.Inner<?> add(java.util.List<? super T> arg0, T... values) throws E;"));
    assert!(
        result
            .text
            .contains("public void read() throws java.io.IOException;")
    );
    Ok(())
}

#[test]
fn omits_values_code_initializers_bridges_and_synthetic_members() -> anyhow::Result<()> {
    let mut file = Fixture::default();
    file.pool.push(5);
    file.pool.extend(876543210123_i64.to_be_bytes());
    file.entries += 2;
    let value = file.attribute("ConstantValue", &[0, 1]);
    file.member(0x19, "ID", "J", vec![value]);
    let code = file.attribute("Code", b"hidden bytecode");
    file.member(1, "run", "()V", vec![code]);
    file.member(8, "<clinit>", "()V", vec![]);
    file.member(0x41, "bridge", "()V", vec![]);
    file.member(0x1008, "generated", "I", vec![]);
    let synthetic = file.attribute("Synthetic", &[]);
    file.member(8, "internal", "()V", vec![synthetic]);
    let result = declaration(&file.simple(), "test/Box")?;
    assert_eq!(
        result.text,
        "package test;\n\npublic class Box {\n    public static final long ID;\n\n    public void run();\n}\n"
    );
    assert_eq!(result.members.len(), 2);
    Ok(())
}

#[test]
fn renders_annotation_enum_and_interface_declarations() -> anyhow::Result<()> {
    let mut annotation = Fixture::default();
    let parent = annotation.class(b"java/lang/annotation/Annotation");
    annotation.interfaces.push(parent);
    let default_value = annotation.attribute("AnnotationDefault", b"hidden default");
    annotation.member(0x401, "value", "()Ljava/lang/String;", vec![default_value]);
    let result = declaration(
        &annotation.build(0x2601, b"Service", "java/lang/Object"),
        "Service",
    )?;
    assert!(result.text.starts_with("public @interface Service {"));
    assert!(result.text.contains("java.lang.String value();"));
    assert!(!result.text.contains("hidden"));

    let mut enumeration = Fixture::default();
    for label in ["FIRST", "SECOND"] {
        enumeration.member(0x4019, label, "LOrder;", vec![]);
    }
    enumeration.member(2, "<init>", "(Ljava/lang/String;II)V", vec![]);
    let result = declaration(
        &enumeration.build(0x4031, b"Order", "java/lang/Enum"),
        "Order",
    )?;
    assert!(
        result
            .text
            .starts_with("public enum Order {\n    FIRST, SECOND;")
    );
    assert!(result.text.contains("private Order(int arg0);"));
    assert_eq!(result.members.get("SECOND").map(Vec::len), Some(1));

    let mut interface = Fixture::default();
    let parent = interface.class(b"java/lang/Runnable");
    interface.interfaces.push(parent);
    interface.member(1, "stop", "()V", vec![]);
    let result = declaration(
        &interface.build(0x601, b"Runner", "java/lang/Object"),
        "Runner",
    )?;
    assert!(
        result
            .text
            .starts_with("public interface Runner extends java.lang.Runnable {")
    );
    assert!(result.text.contains("default void stop();"));
    Ok(())
}

#[test]
fn rejects_wrong_name_invalid_structure_and_every_truncated_prefix() {
    let mut file = Fixture::default();
    file.member(1, "test", "()V", vec![]);
    let valid = file.simple();
    assert!(declaration(&valid, "other/Box").is_err());
    for length in 0..valid.len() {
        assert!(
            declaration(&valid[..length], "test/Box").is_err(),
            "{length}"
        );
    }
    for (index, replacement) in [(0, 0), (7, 1), (10, 255), (11, 255), (valid.len() - 8, 255)] {
        let mut corrupt = valid.clone();
        corrupt[index] = replacement;
        assert!(declaration(&corrupt, "test/Box").is_err(), "{index}");
    }
    let mut appended = valid;
    appended.push(1);
    assert!(declaration(&appended, "test/Box").is_err());
}

#[test]
fn rejects_unsafe_names_and_malformed_descriptors() {
    for (name, descriptor) in [
        ("x;\n}", "I"),
        ("x\u{202e}", "I"),
        ("x", "[V"),
        ("x", "(V)V"),
        ("x", "Lmissing"),
        ("x", "(L;)V"),
        ("x", "()Vextra"),
        ("x", "Tbad;"),
        ("x", "Ljava//lang/String;"),
        ("<init>", "()I"),
    ] {
        let mut file = Fixture::default();
        file.member(1, name, descriptor, vec![]);
        assert!(
            declaration(&file.simple(), "test/Box").is_err(),
            "{name} {descriptor}"
        );
    }
    for name in [
        b"bad\0name".as_slice(),
        b"bad\xed\xa0\x81",
        b"bad\xf0\x90\x90\x80",
    ] {
        let file = Fixture::default().build(1, name, "java/lang/Object");
        assert!(declaration(&file, "bad𐐀").is_err());
    }
}

#[test]
fn bounds_lengths_dimensions_repeated_references_and_recursive_types() {
    let mut file = Fixture::default();
    let mut attr = file.attribute("Code", &[]);
    attr[2..].copy_from_slice(&u32::MAX.to_be_bytes());
    file.member(1, "test", "()V", vec![attr]);
    assert!(declaration(&file.simple(), "test/Box").is_err());
    let mut file = Fixture::default();
    file.member(1, "field", &format!("{}I", "[".repeat(256)), vec![]);
    assert!(declaration(&file.simple(), "test/Box").is_err());
    let mut file = Fixture::default();
    let signature = file.signature(&format!(
        "{}TT;{}",
        "LList<".repeat(6000),
        ">;".repeat(6000)
    ));
    file.member(1, "nested", "LList;", vec![signature]);
    assert!(declaration(&file.simple(), "test/Box").is_err());
    let mut file = Fixture::default();
    let huge = file.class("A".repeat(64000).as_bytes());
    file.interfaces.resize(65535, huge);
    assert!(declaration(&file.simple(), "test/Box").is_err());
    let mut oversized = Fixture::default().simple();
    oversized.resize(16 * 1024 * 1024 + 1, 0);
    assert!(declaration(&oversized, "test/Box").is_err());
}

#[test]
fn hides_constructor_captures_before_identifying_the_last_vararg() -> anyhow::Result<()> {
    let mut file = Fixture::default();
    let mut data = vec![3];
    for (name, flags) in [
        ("this$0", 0x8010_u16),
        ("options", 0),
        ("val$value", 0x1010),
    ] {
        data.extend(file.utf(name.as_bytes()).to_be_bytes());
        data.extend(flags.to_be_bytes());
    }
    let parameters = file.attribute("MethodParameters", &data);
    file.member(
        0x80,
        "<init>",
        "(Ltest/Outer;[Ltest/Option;Z)V",
        vec![parameters],
    );
    let result = declaration(&file.simple(), "test/Box")?;
    assert!(result.text.contains("Box(test.Option... options);"));
    Ok(())
}

#[test]
fn names_inner_classes_and_omits_the_enclosing_instance_from_constructors() -> anyhow::Result<()> {
    let mut file = Fixture::default();
    let class = file.class(b"test/Outer$Nested");
    let outer = file.class(b"test/Outer");
    let simple = file.utf(b"Nested");
    let data = [1, class, outer, simple, 0x4]
        .map(u16::to_be_bytes)
        .concat();
    let attribute = file.attribute("InnerClasses", &data);
    file.attributes.push(attribute);
    file.member(1, "<init>", "(Ltest/Outer;I)V", vec![]);
    let result = declaration(
        &file.build_class(0x21, class, "java/lang/Object"),
        "test/Outer$Nested",
    )?;
    assert_eq!(result.text.get(result.name), Some("Nested"));
    assert!(result.text.contains("protected class Nested {"));
    assert!(result.text.contains("public Nested(int arg0);"));
    Ok(())
}

#[test]
fn exposes_record_components_without_repeating_their_backing_fields() -> anyhow::Result<()> {
    let mut file = Fixture::default();
    let name = file.utf(b"value");
    let descriptor = file.utf(b"Ljava/lang/String;");
    let data = [1, name, descriptor, 0].map(u16::to_be_bytes).concat();
    let record = file.attribute("Record", &data);
    file.attributes.push(record);
    file.member(0x12, "value", "Ljava/lang/String;", vec![]);
    file.member(1, "value", "()Ljava/lang/String;", vec![]);
    let result = declaration(&file.build(0x31, b"Item", "java/lang/Record"), "Item")?;
    assert!(
        result
            .text
            .contains("public record Item(java.lang.String value) {")
    );
    assert!(!result.text.contains("private final"));
    assert_eq!(result.members.get("value").map(Vec::len), Some(2));
    Ok(())
}

#[test]
fn rejects_conflicting_signatures_and_invalid_method_slots() {
    let mut file = Fixture::default();
    let signature = file.signature("Ljava/lang/Thread;");
    file.attributes.push(signature);
    assert!(declaration(&file.simple(), "test/Box").is_err());
    for (descriptor, signature) in [
        ("I", "TT;"),
        ("Ljava/util/List;", "Ljava/util/List<>;"),
        ("Ljava/util/List;", "Ljava/util/Set<TT;>;"),
        ("(I)V", "(TT;)V"),
        ("()V", "()TT;"),
        ("()V", "(I)V"),
    ] {
        let mut file = Fixture::default();
        let signature = file.signature(signature);
        file.member(1, "test", descriptor, vec![signature]);
        assert!(
            declaration(&file.simple(), "test/Box").is_err(),
            "{descriptor}"
        );
    }
    for arguments in ["D".repeat(128), "I".repeat(255)] {
        let mut file = Fixture::default();
        file.member(1, "test", &format!("({arguments})V"), vec![]);
        assert!(declaration(&file.simple(), "test/Box").is_err());
    }
}

#[test]
fn bounds_are_inclusive_and_unknown_attributes_do_not_change_the_declaration() -> anyhow::Result<()>
{
    let mut file = Fixture::default();
    let opaque = file.attribute("FutureMetadata", b"not declaration text");
    file.attributes.push(opaque);
    let dimensions = "[".repeat(255);
    file.member(1, "array", &format!("{dimensions}I"), vec![]);
    file.member(9, "maxArgs", &format!("({})V", "I".repeat(255)), vec![]);
    let nested = file.signature(&format!(
        "{}TT;{}",
        "LList<".repeat(super::MAX_DEPTH),
        ">;".repeat(super::MAX_DEPTH)
    ));
    file.member(1, "lists", "LList;", vec![nested]);
    let result = declaration(&file.simple(), "test/Box")?;
    assert!(!result.text.contains("not declaration text"));
    assert!(result.text.contains("int arg254);"));
    assert!(
        result
            .text
            .contains(&format!("int{} array;", "[]".repeat(255)))
    );
    assert!(result.text.contains(&format!(
        "{}T{} lists;",
        "List<".repeat(super::MAX_DEPTH),
        ">".repeat(super::MAX_DEPTH)
    )));
    Ok(())
}

#[test]
fn rejects_corrupt_attribute_references_and_impossible_class_headers() {
    let mut file = Fixture::default();
    let invalid = file.attribute("Signature", &[0xff, 0xff]);
    file.attributes.push(invalid);
    assert!(declaration(&file.simple(), "test/Box").is_err());
    let mut file = Fixture::default();
    let invalid = file.attribute("Exceptions", &[0, 1, 0, 0]);
    file.member(1, "test", "()V", vec![invalid]);
    assert!(declaration(&file.simple(), "test/Box").is_err());
    let mut file = Fixture::default();
    let duplicate = file.signature("Ljava/lang/Object;");
    file.attributes.extend([duplicate.clone(), duplicate]);
    assert!(declaration(&file.simple(), "test/Box").is_err());
    for flags in [0x0411, 0x2001, 0x0201, 0x8000] {
        let file = Fixture::default().build(flags, b"Box", "java/lang/Object");
        assert!(declaration(&file, "Box").is_err(), "{flags:#x}");
    }
}
