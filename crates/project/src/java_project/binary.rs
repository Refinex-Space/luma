use std::{borrow::Cow, cell::Cell, collections::BTreeMap, ops::Range};

use anyhow::{Context as _, Result, bail, ensure};

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::{test_class, test_module};

pub(crate) const MAX_CLASS: usize = 16 * 1024 * 1024;
const MAX_DECLARATION: usize = 4 * 1024 * 1024;
const MAX_DEPTH: usize = 48;

const PUBLIC: u16 = 0x0001;
const PRIVATE: u16 = 0x0002;
const PROTECTED: u16 = 0x0004;
const STATIC: u16 = 0x0008;
const FINAL: u16 = 0x0010;
const SUPER: u16 = 0x0020;
const BRIDGE: u16 = 0x0040;
const VARARGS: u16 = 0x0080;
const INTERFACE: u16 = 0x0200;
const ABSTRACT: u16 = 0x0400;
const SYNTHETIC: u16 = 0x1000;
const ANNOTATION: u16 = 0x2000;
const ENUM: u16 = 0x4000;
const MODULE: u16 = 0x8000;

#[derive(Debug, Default)]
pub(crate) struct Declaration {
    pub(crate) text: String,
    pub(crate) name: Range<usize>,
    pub(crate) members: BTreeMap<String, Vec<Range<usize>>>,
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Result<&'a [u8]> {
        let (value, rest) = self
            .0
            .split_at_checked(length)
            .context("Truncated class file")?;
        self.0 = rest;
        Ok(value)
    }

    fn byte(&mut self) -> Result<u8> {
        let (&value, rest) = self.0.split_first().context("Truncated class file")?;
        self.0 = rest;
        Ok(value)
    }

    fn short(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into()?))
    }

    fn word(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into()?))
    }

    fn finish(self) -> Result<()> {
        ensure!(self.0.is_empty(), "Unexpected trailing class data");
        Ok(())
    }
}

enum Constant<'a> {
    Utf(Cow<'a, str>),
    Class(u16),
    Module(u16),
    Other,
}

struct Pool<'a> {
    entries: Vec<Constant<'a>>,
    // Many references can reuse a single long signature. Bound the expanded work as well as the file.
    remaining: Cell<usize>,
}

impl<'a> Pool<'a> {
    fn read(input: &mut Reader<'a>) -> Result<Self> {
        let count = usize::from(input.short()?);
        ensure!(count > 1, "Missing constant pool");
        let mut entries = vec![Constant::Other];
        while entries.len() < count {
            let constant = match input.byte()? {
                1 => {
                    let length = input.short()?;
                    let bytes = input.take(length.into())?;
                    // An unpaired surrogate can occur in a string literal, never in a displayed name.
                    modified_utf8(bytes).map_or(Constant::Other, Constant::Utf)
                }
                7 => Constant::Class(input.short()?),
                19 => Constant::Module(input.short()?),
                tag => {
                    let length = match tag {
                        3 | 4 | 9..=12 | 17 | 18 => 4,
                        5 | 6 => {
                            entries.push(Constant::Other);
                            ensure!(entries.len() < count, "Missing wide constant slot");
                            8
                        }
                        8 | 16 | 20 => 2,
                        15 => 3,
                        _ => bail!("Unknown constant tag"),
                    };
                    input.take(length)?;
                    Constant::Other
                }
            };
            entries.push(constant);
        }
        Ok(Self {
            entries,
            remaining: Cell::new(MAX_CLASS),
        })
    }

    fn utf(&self, index: u16) -> Result<&str> {
        let Some(Constant::Utf(value)) = self.entries.get(usize::from(index)) else {
            bail!("Invalid class string reference");
        };
        self.remaining.set(
            self.remaining
                .get()
                .checked_sub(value.len())
                .context("Class metadata too large")?,
        );
        Ok(value)
    }

    fn class(&self, index: u16) -> Result<&str> {
        let Some(Constant::Class(name)) = self.entries.get(usize::from(index)) else {
            bail!("Invalid class reference");
        };
        let name = self.utf(*name)?;
        ensure!(
            name.split('/').all(identifier),
            "Invalid internal class name"
        );
        Ok(name)
    }

    fn classes(&self, input: &mut Reader<'_>) -> Result<Vec<String>> {
        (0..input.short()?)
            .map(|_| Ok(qualified(self.class(input.short()?)?)))
            .collect()
    }
}

fn modified_utf8(mut bytes: &[u8]) -> Option<Cow<'_, str>> {
    if bytes.iter().any(|byte| *byte == 0 || *byte >= 0xf0) {
        return None;
    }
    if let Ok(text) = str::from_utf8(bytes) {
        return Some(Cow::Borrowed(text));
    }
    // JVMS 4.4.7 uses two UTF-16 surrogate triples for supplementary code points.
    let mut text = String::new();
    while !bytes.is_empty() {
        let valid = match str::from_utf8(bytes) {
            Ok(rest) => {
                text.push_str(rest);
                break;
            }
            Err(error) => error.valid_up_to(),
        };
        text.push_str(str::from_utf8(bytes.get(..valid)?).ok()?);
        match bytes.get(valid..)? {
            [0xc0, 0x80, rest @ ..] => {
                text.push('\0');
                bytes = rest;
            }
            [
                0xed,
                high @ 0xa0..=0xaf,
                first @ 0x80..=0xbf,
                0xed,
                low @ 0xb0..=0xbf,
                second @ 0x80..=0xbf,
                rest @ ..,
            ] => {
                let upper = (u32::from(high & 15) << 6) | u32::from(first & 63);
                let lower = (u32::from(low & 15) << 6) | u32::from(second & 63);
                text.push(char::from_u32(0x10000 + (upper << 10) + lower)?);
                bytes = rest;
            }
            _ => return None,
        }
    }
    Some(Cow::Owned(text))
}

fn identifier(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|character| {
            character.is_alphanumeric() || matches!(character, '_' | '$' | '\u{0300}'..='\u{036f}')
        })
}

fn qualified(name: &str) -> String {
    name.replace(['/', '$'], ".")
}

fn same_erasure(generic: &str, erased: &str) -> bool {
    let mut depth = 0;
    generic
        .chars()
        .filter(|character| {
            match character {
                '<' => depth += 1,
                '>' => depth -= 1,
                _ => return depth == 0,
            }
            false
        })
        .eq(erased.chars())
}

fn compatible_type(mut generic: &str, mut erased: &str) -> bool {
    if same_erasure(generic, erased) {
        return true;
    }
    // A type variable can be declared on an enclosing class absent from this byte snapshot.
    while let Some(element) = generic.strip_suffix("[]") {
        let Some(raw) = erased.strip_suffix("[]") else {
            return false;
        };
        generic = element;
        erased = raw;
    }
    let primitive = |name| {
        matches!(
            name,
            "void" | "int" | "byte" | "short" | "long" | "boolean" | "char" | "float" | "double"
        )
    };
    identifier(generic) && !primitive(generic) && !primitive(erased)
}

#[derive(Default)]
struct Attributes<'a> {
    signature: Option<&'a str>,
    parameters: Option<&'a [u8]>,
    exceptions: Option<&'a [u8]>,
    inner_classes: Option<&'a [u8]>,
    record: Option<&'a [u8]>,
    synthetic: bool,
}

impl<'a> Attributes<'a> {
    fn read(input: &mut Reader<'a>, pool: &'a Pool<'_>) -> Result<Self> {
        let mut attributes = Self::default();
        for _ in 0..input.short()? {
            let name = pool.utf(input.short()?)?;
            let length = input.word()?;
            let bytes = input.take(length as usize)?;
            let destination = match name {
                "Signature" => {
                    ensure!(
                        attributes.signature.is_none() && length == 2,
                        "Invalid signature attribute"
                    );
                    attributes.signature = Some(pool.utf(Reader(bytes).short()?)?);
                    continue;
                }
                "Synthetic" => {
                    ensure!(length == 0, "Invalid synthetic attribute");
                    attributes.synthetic = true;
                    continue;
                }
                "MethodParameters" => &mut attributes.parameters,
                "Exceptions" => &mut attributes.exceptions,
                "InnerClasses" => &mut attributes.inner_classes,
                "Record" => &mut attributes.record,
                _ => continue,
            };
            ensure!(
                destination.replace(bytes).is_none(),
                "Duplicate class attribute"
            );
        }
        Ok(attributes)
    }
}

struct Member<'a> {
    flags: u16,
    name: &'a str,
    descriptor: &'a str,
    attributes: Attributes<'a>,
}

impl<'a> Member<'a> {
    fn read(input: &mut Reader<'a>, pool: &'a Pool<'_>, methods: bool) -> Result<Vec<Self>> {
        let mut members = Vec::new();
        for _ in 0..input.short()? {
            let flags = input.short()?;
            let name = pool.utf(input.short()?)?;
            let descriptor = pool.utf(input.short()?)?;
            let attributes = Attributes::read(input, pool)?;
            if attributes.synthetic
                || flags & SYNTHETIC != 0
                || methods && (name == "<clinit>" || flags & BRIDGE != 0)
            {
                continue;
            }
            ensure!(
                identifier(name) || methods && name == "<init>",
                "Invalid member name"
            );
            members.push(Self {
                flags,
                name,
                descriptor,
                attributes,
            });
        }
        Ok(members)
    }

    fn field_type(&self) -> Result<String> {
        let mut descriptor = Signature::new(self.descriptor, false);
        let erased = descriptor.java_type(0)?;
        descriptor.finish()?;
        if let Some(signature) = self.attributes.signature {
            let mut signature = Signature::new(signature, true);
            let field_type = signature.reference(0)?;
            signature.finish()?;
            ensure!(
                compatible_type(&field_type, &erased),
                "Conflicting field signature"
            );
            Ok(field_type)
        } else {
            Ok(erased)
        }
    }
}

struct Signature<'a> {
    rest: &'a str,
    generic: bool,
}

impl<'a> Signature<'a> {
    fn new(rest: &'a str, generic: bool) -> Self {
        Self { rest, generic }
    }

    fn eat(&mut self, marker: char) -> bool {
        if let Some(rest) = self.rest.strip_prefix(marker) {
            self.rest = rest;
            true
        } else {
            false
        }
    }

    fn finish(self) -> Result<()> {
        ensure!(self.rest.is_empty(), "Unexpected trailing signature data");
        Ok(())
    }

    fn name(&mut self, delimiters: &[char]) -> Result<&'a str> {
        let end = self
            .rest
            .find(delimiters)
            .context("Unterminated class signature")?;
        let (name, rest) = self.rest.split_at(end);
        self.rest = rest;
        Ok(name)
    }

    fn reference(&mut self, depth: usize) -> Result<String> {
        ensure!(
            self.rest.starts_with(['[', 'T', 'L']),
            "Expected a Java reference type"
        );
        self.java_type(depth)
    }

    fn java_type(&mut self, depth: usize) -> Result<String> {
        ensure!(depth <= MAX_DEPTH, "Generic type too deeply nested");
        let mut dimensions = 0;
        while self.eat('[') {
            dimensions += 1;
            ensure!(dimensions <= 255, "Too many array dimensions");
        }
        let mut value = if self.eat('L') {
            self.class_type(depth)?
        } else if self.generic && self.eat('T') {
            let variable = self.name(&[';'])?;
            ensure!(
                identifier(variable) && self.eat(';'),
                "Invalid type variable"
            );
            variable.to_owned()
        } else {
            let primitive = match self.rest.as_bytes().first() {
                Some(b'B') => "byte",
                Some(b'C') => "char",
                Some(b'D') => "double",
                Some(b'F') => "float",
                Some(b'I') => "int",
                Some(b'J') => "long",
                Some(b'S') => "short",
                Some(b'Z') => "boolean",
                _ => bail!("Invalid Java type descriptor"),
            };
            self.rest = self.rest.get(1..).context("Invalid primitive type")?;
            primitive.to_owned()
        };
        for _ in 0..dimensions {
            value.push_str("[]");
        }
        Ok(value)
    }

    fn class_type(&mut self, depth: usize) -> Result<String> {
        let name = self.name(&[';', '<', '.'])?;
        ensure!(name.split('/').all(identifier), "Invalid class type");
        let mut value = qualified(name);
        loop {
            if self.generic && self.eat('<') {
                value.push('<');
                loop {
                    if self.eat('*') {
                        value.push('?');
                    } else {
                        if self.eat('+') {
                            value.push_str("? extends ");
                        } else if self.eat('-') {
                            value.push_str("? super ");
                        }
                        value.push_str(&self.reference(depth + 1)?);
                    }
                    if self.eat('>') {
                        value.push('>');
                        break;
                    }
                    value.push_str(", ");
                }
            }
            if self.eat(';') {
                return Ok(value);
            }
            ensure!(self.generic && self.eat('.'), "Invalid nested type");
            let nested = self.name(&[';', '<', '.'])?;
            ensure!(identifier(nested), "Invalid nested class name");
            value.push('.');
            value.push_str(nested);
        }
    }

    fn type_parameters(&mut self) -> Result<String> {
        if !self.generic || !self.eat('<') {
            return Ok(String::new());
        }
        let mut parameters = String::from("<");
        loop {
            let variable = self.name(&[':'])?;
            ensure!(
                identifier(variable) && self.eat(':'),
                "Invalid type parameter"
            );
            parameters.push_str(variable);
            let mut bounds = Vec::new();
            if self.rest.starts_with(['[', 'T', 'L']) {
                let bound = self.reference(0)?;
                if bound != "java.lang.Object" {
                    bounds.push(bound);
                }
            }
            while self.eat(':') {
                bounds.push(self.reference(0)?);
            }
            if !bounds.is_empty() {
                parameters.push_str(" extends ");
                parameters.push_str(&bounds.join(" & "));
            }
            if self.eat('>') {
                parameters.push('>');
                return Ok(parameters);
            }
            parameters.push_str(", ");
        }
    }

    fn method(mut self) -> Result<Method> {
        let generics = self.type_parameters()?;
        ensure!(self.eat('('), "Missing method parameters");
        let mut parameters = Vec::new();
        while !self.eat(')') {
            ensure!(parameters.len() < 255, "Too many method parameters");
            parameters.push(self.java_type(0)?);
        }
        let returns = if self.eat('V') {
            "void".to_owned()
        } else {
            self.java_type(0)?
        };
        let mut exceptions = Vec::new();
        while self.generic && self.eat('^') {
            ensure!(
                self.rest.starts_with(['L', 'T']),
                "Invalid throws signature"
            );
            exceptions.push(self.reference(0)?);
        }
        self.finish()?;
        Ok(Method {
            generics,
            parameters,
            returns,
            exceptions,
        })
    }
}

struct Method {
    generics: String,
    parameters: Vec<String>,
    returns: String,
    exceptions: Vec<String>,
}

impl Member<'_> {
    fn method(&self, pool: &Pool<'_>, enumeration: bool, outer: Option<&str>) -> Result<Method> {
        let constructor = self.name == "<init>";
        let mut erased = Signature::new(self.descriptor, false).method()?;
        let count = erased.parameters.len();
        let mut slots = usize::from(self.flags & STATIC == 0);
        for parameter in &erased.parameters {
            slots += if matches!(parameter.as_str(), "long" | "double") {
                2
            } else {
                1
            };
        }
        ensure!(slots <= 255, "Too many argument slots");
        let mut names = vec![None; count];
        let mut hidden = vec![false; count];
        if let Some(bytes) = self.attributes.parameters {
            let mut input = Reader(bytes);
            ensure!(
                usize::from(input.byte()?) == count,
                "Invalid method parameter count"
            );
            for (name, hidden) in names.iter_mut().zip(&mut hidden) {
                let index = input.short()?;
                let flags = input.short()?;
                if index != 0 {
                    let parameter = pool.utf(index)?;
                    ensure!(identifier(parameter), "Invalid parameter name");
                    *name = Some(parameter);
                }
                *hidden = constructor
                    && (flags & SYNTHETIC != 0
                        || flags & 0x8000 != 0
                            && name.is_some_and(|name| name.starts_with("this$")));
            }
            input.finish()?;
        }
        // Without MethodParameters only the leading enum and enclosing-instance arguments are known.
        let prefix =
            if constructor && enumeration && self.descriptor.starts_with("(Ljava/lang/String;I") {
                2
            } else if constructor
                && outer.is_some()
                && erased.parameters.first().map(String::as_str) == outer
            {
                1
            } else {
                0
            };
        hidden
            .get_mut(..prefix)
            .context("Missing constructor parameters")?
            .fill(true);
        ensure!(
            !constructor || erased.returns == "void",
            "Invalid constructor descriptor"
        );
        // A generic Signature may already omit captures, including ones *after* a vararg.
        let remove_hidden = |parameters: &mut Vec<String>| {
            let mut positions = hidden.iter();
            parameters.retain(|_| positions.next() == Some(&false));
        };
        remove_hidden(&mut erased.parameters);
        let mut method = if let Some(signature) = self.attributes.signature {
            let mut generic = Signature::new(signature, true).method()?;
            if generic.parameters.len() == count {
                remove_hidden(&mut generic.parameters);
            }
            ensure!(
                compatible_type(&generic.returns, &erased.returns)
                    && generic
                        .parameters
                        .iter()
                        .zip(&erased.parameters)
                        .all(|(generic, erased)| compatible_type(generic, erased)),
                "Conflicting method signature"
            );
            generic
        } else {
            erased
        };
        let names = names
            .into_iter()
            .zip(hidden)
            .filter_map(|(name, hidden)| (!hidden).then_some(name))
            .collect::<Vec<_>>();
        ensure!(
            method.parameters.len() == names.len(),
            "Inconsistent method signature"
        );
        if self.flags & VARARGS != 0 {
            let last = method.parameters.last_mut().context("Missing varargs")?;
            let element = last.strip_suffix("[]").context("Unexpected varargs type")?;
            *last = format!("{element}...");
        }
        for (index, (parameter, name)) in method.parameters.iter_mut().zip(names).enumerate() {
            parameter.push(' ');
            if let Some(name) = name {
                parameter.push_str(name);
            } else {
                parameter.push_str(&format!("arg{index}"));
            }
        }
        if let Some(bytes) = self.attributes.exceptions {
            let mut input = Reader(bytes);
            let exceptions = pool.classes(&mut input)?;
            input.finish()?;
            if method.exceptions.is_empty() {
                method.exceptions = exceptions;
            }
        }
        Ok(method)
    }
}

struct Class<'a> {
    name: &'a str,
    flags: u16,
    outer: Option<String>,
}

impl<'a> Class<'a> {
    fn inner_class(&mut self, bytes: &[u8], pool: &'a Pool<'_>, index: u16) -> Result<()> {
        let mut input = Reader(bytes);
        for _ in 0..input.short()? {
            let inner = input.short()?;
            let outer = input.short()?;
            let name = input.short()?;
            let flags = input.short()?;
            if inner == index && name != 0 {
                let simple = pool.utf(name)?;
                ensure!(
                    identifier(simple) && self.name.ends_with(simple),
                    "Invalid inner class name"
                );
                self.name = simple;
                let visibility = PUBLIC | PRIVATE | PROTECTED | STATIC;
                self.flags = (self.flags & !visibility) | (flags & visibility);
                if outer != 0 && flags & STATIC == 0 {
                    self.outer = Some(qualified(pool.class(outer)?));
                }
            }
        }
        input.finish()
    }
}

impl Declaration {
    fn member(&mut self, name: &str) {
        let start = self.text.len();
        self.text.push_str(name);
        self.members
            .entry(name.to_owned())
            .or_default()
            .push(start..self.text.len());
    }

    fn modifiers(&mut self, flags: u16, modifiers: &[(u16, &str)]) {
        for &(flag, text) in modifiers {
            if flags & flag != 0 {
                self.text.push_str(text);
            }
        }
    }

    fn access(&mut self, flags: u16) {
        self.modifiers(
            flags,
            &[
                (PUBLIC, "public "),
                (PROTECTED, "protected "),
                (PRIVATE, "private "),
                (STATIC, "static "),
            ],
        );
    }

    fn record_components(&mut self, bytes: &[u8], pool: &Pool<'_>) -> Result<()> {
        let mut input = Reader(bytes);
        self.text.push('(');
        for index in 0..input.short()? {
            if index != 0 {
                self.text.push_str(", ");
            }
            let component = Member {
                flags: 0,
                name: pool.utf(input.short()?)?,
                descriptor: pool.utf(input.short()?)?,
                attributes: Attributes::read(&mut input, pool)?,
            };
            ensure!(identifier(component.name), "Invalid record component");
            self.text.push_str(&component.field_type()?);
            self.text.push(' ');
            self.member(component.name);
            ensure!(
                self.text.len() <= MAX_DECLARATION,
                "Record declaration too large"
            );
        }
        self.text.push(')');
        input.finish()
    }

    fn header(
        &mut self,
        class: &Class<'_>,
        pool: &Pool<'_>,
        attributes: &Attributes<'_>,
        mut parent: String,
        mut interfaces: Vec<String>,
    ) -> Result<()> {
        let flags = class.flags;
        self.access(flags);
        if flags & ANNOTATION != 0 {
            self.text.push_str("@interface ");
        } else if flags & INTERFACE != 0 {
            self.text.push_str("interface ");
        } else if flags & ENUM != 0 {
            self.text.push_str("enum ");
        } else if attributes.record.is_some() {
            self.text.push_str("record ");
        } else {
            self.modifiers(flags, &[(ABSTRACT, "abstract "), (FINAL, "final ")]);
            self.text.push_str("class ");
        }
        let start = self.text.len();
        self.text.push_str(class.name);
        self.name = start..self.text.len();
        if let Some(signature) = attributes.signature {
            let mut signature = Signature::new(signature, true);
            self.text.push_str(&signature.type_parameters()?);
            ensure!(signature.eat('L'), "Invalid generic superclass");
            let generic_parent = signature.class_type(0)?;
            ensure!(
                same_erasure(&generic_parent, &parent),
                "Conflicting superclass signature"
            );
            parent = generic_parent;
            for interface in &mut interfaces {
                ensure!(signature.eat('L'), "Invalid generic interface");
                let generic = signature.class_type(0)?;
                ensure!(
                    same_erasure(&generic, interface),
                    "Conflicting interface signature"
                );
                *interface = generic;
            }
            signature.finish()?;
        }
        if let Some(bytes) = attributes.record {
            self.record_components(bytes, pool)?;
        } else if flags & (INTERFACE | ENUM) == 0
            && !parent.is_empty()
            && parent != "java.lang.Object"
        {
            self.text.push_str(" extends ");
            self.text.push_str(&parent);
        }
        if !interfaces.is_empty() && flags & ANNOTATION == 0 {
            self.text.push_str(if flags & INTERFACE != 0 {
                " extends "
            } else {
                " implements "
            });
            self.text.push_str(&interfaces.join(", "));
        }
        self.text.push_str(" {\n");
        Ok(())
    }

    fn fields(&mut self, fields: &[Member<'_>], enumeration: bool) -> Result<()> {
        if enumeration {
            self.text.push_str("    ");
            for (index, field) in fields
                .iter()
                .filter(|field| field.flags & ENUM != 0)
                .enumerate()
            {
                if index > 0 {
                    self.text.push_str(", ");
                }
                self.member(field.name);
            }
            self.text.push_str(";\n");
        }
        for field in fields {
            if enumeration && field.flags & ENUM != 0 {
                continue;
            }
            self.text.push_str("    ");
            self.access(field.flags);
            self.modifiers(
                field.flags,
                &[
                    (FINAL, "final "),
                    (0x0040, "volatile "),
                    (0x0080, "transient "),
                ],
            );
            self.text.push_str(&field.field_type()?);
            self.text.push(' ');
            self.member(field.name);
            self.text.push_str(";\n");
            ensure!(
                self.text.len() <= MAX_DECLARATION,
                "Field declarations too large"
            );
        }
        Ok(())
    }

    fn methods(
        &mut self,
        class: &Class<'_>,
        methods: &[Member<'_>],
        pool: &Pool<'_>,
    ) -> Result<()> {
        let interface = class.flags & INTERFACE != 0;
        for member in methods {
            let method = member.method(pool, class.flags & ENUM != 0, class.outer.as_deref())?;
            self.text.push_str("    ");
            self.access(member.flags);
            if interface {
                if member.flags & (ABSTRACT | STATIC | PRIVATE) == 0 {
                    self.text.push_str("default ");
                }
            } else {
                self.modifiers(member.flags, &[(ABSTRACT, "abstract ")]);
            }
            self.modifiers(
                member.flags,
                &[
                    (FINAL, "final "),
                    (0x0020, "synchronized "),
                    (0x0100, "native "),
                    (0x0800, "strictfp "),
                ],
            );
            if !method.generics.is_empty() {
                self.text.push_str(&method.generics);
                self.text.push(' ');
            }
            if member.name == "<init>" {
                self.member(class.name);
            } else {
                self.text.push_str(&method.returns);
                self.text.push(' ');
                self.member(member.name);
            }
            self.text.push('(');
            self.text.push_str(&method.parameters.join(", "));
            self.text.push(')');
            if !method.exceptions.is_empty() {
                self.text.push_str(" throws ");
                self.text.push_str(&method.exceptions.join(", "));
            }
            self.text.push_str(";\n");
            ensure!(
                self.text.len() <= MAX_DECLARATION,
                "Method declarations too large"
            );
        }
        Ok(())
    }
}

pub(crate) fn verify_name(bytes: &[u8], expected: &str) -> Result<()> {
    parse(bytes, expected, None)
}

pub(crate) fn declaration(bytes: &[u8], expected: &str) -> Result<Declaration> {
    let mut result = Declaration::default();
    parse(bytes, expected, Some(&mut result))?;
    Ok(result)
}

fn header(bytes: &[u8]) -> Result<(Reader<'_>, Pool<'_>, u16)> {
    ensure!(bytes.len() <= MAX_CLASS, "Class file too large");
    let mut input = Reader(bytes);
    ensure!(input.word()? == 0xcafebabe, "Missing class file magic");
    let minor = input.short()?;
    let major = input.short()?;
    ensure!(
        major >= 45 && (major < 56 || matches!(minor, 0 | 65535)),
        "Invalid class version"
    );
    let pool = Pool::read(&mut input)?;
    Ok((input, pool, major))
}

pub(crate) fn module_name(bytes: &[u8]) -> Result<String> {
    let (mut input, pool, major) = header(bytes)?;
    ensure!(
        major >= 53 && input.short()? == MODULE,
        "Expected a Java module descriptor"
    );
    let Some(Constant::Class(index)) = pool.entries.get(usize::from(input.short()?)) else {
        bail!("Missing module descriptor class");
    };
    // A module descriptor has no superclass, interfaces, fields or methods.
    ensure!(
        pool.utf(*index)? == "module-info" && input.take(8)? == [0; 8],
        "Invalid module descriptor class"
    );
    let mut name = None;
    for _ in 0..input.short()? {
        let attribute = pool.utf(input.short()?)?;
        let length = input.word()?;
        let contents = input.take(length as usize)?;
        if attribute != "Module" {
            continue;
        }
        ensure!(name.is_none(), "Duplicate Java module descriptor");
        let mut descriptor = Reader(contents);
        let Some(Constant::Module(index)) = pool.entries.get(usize::from(descriptor.short()?))
        else {
            bail!("Expected a Java module name constant");
        };
        let module = pool.utf(*index)?;
        ensure!(
            module.split('.').all(super::package_part),
            "Invalid Java module name"
        );
        name = Some(module.to_owned());

        // JVMS 4.7.25 stores variable-width exports, opens and provides tables.
        // Check their extents without resolving the entire dependency graph.
        let skip_table = |input: &mut Reader<'_>, width: usize| -> Result<()> {
            let count = usize::from(input.short()?);
            input.take(count * width)?;
            Ok(())
        };
        descriptor.take(4)?;
        skip_table(&mut descriptor, 6)?;
        for _ in 0..2 {
            for _ in 0..descriptor.short()? {
                descriptor.take(4)?;
                skip_table(&mut descriptor, 2)?;
            }
        }
        skip_table(&mut descriptor, 2)?;
        for _ in 0..descriptor.short()? {
            descriptor.short()?;
            skip_table(&mut descriptor, 2)?;
        }
        descriptor.finish()?;
    }
    input.finish()?;
    name.context("Missing Java module descriptor")
}

fn parse(bytes: &[u8], expected: &str, result: Option<&mut Declaration>) -> Result<()> {
    let (mut input, pool, _) = header(bytes)?;
    let flags = input.short()?;
    ensure!(
        flags & MODULE == 0
            && flags & (FINAL | ABSTRACT) != (FINAL | ABSTRACT)
            && (flags & ANNOTATION == 0 || flags & INTERFACE != 0)
            && (flags & INTERFACE == 0 || flags & (ABSTRACT | ENUM | SUPER) == ABSTRACT),
        "Invalid class modifiers"
    );
    let index = input.short()?;
    let name = pool.class(index)?;
    ensure!(name == expected, "Unexpected binary class name");
    let parent = match input.short()? {
        0 if name == "java/lang/Object" => String::new(),
        index => qualified(pool.class(index)?),
    };
    let interfaces = pool.classes(&mut input)?;
    let mut fields = Member::read(&mut input, &pool, false)?;
    let methods = Member::read(&mut input, &pool, true)?;
    let attributes = Attributes::read(&mut input, &pool)?;
    input.finish()?;

    // Launch checks need the exact binary name, independent of whether the
    // decompiler can render every generic signature or compiler extension.
    let Some(result) = result else {
        return Ok(());
    };
    let name = if let Some((package, name)) = name.rsplit_once('/') {
        result.text.push_str("package ");
        result.text.push_str(&package.replace('/', "."));
        result.text.push_str(";\n\n");
        name
    } else {
        name
    };
    let mut class = Class {
        flags,
        name,
        outer: None,
    };
    if let Some(inner) = attributes.inner_classes {
        class.inner_class(inner, &pool, index)?;
    }
    result.header(&class, &pool, &attributes, parent, interfaces)?;
    if attributes.record.is_some() {
        fields
            .retain(|field| field.flags & STATIC != 0 || !result.members.contains_key(field.name));
    }
    let enumeration = class.flags & ENUM != 0;
    result.fields(&fields, enumeration)?;
    if (!fields.is_empty() || enumeration) && !methods.is_empty() {
        result.text.push('\n');
    }
    result.methods(&class, &methods, &pool)?;
    result.text.push_str("}\n");
    ensure!(
        result.text.len() <= MAX_DECLARATION,
        "Class declaration too large"
    );
    Ok(())
}
