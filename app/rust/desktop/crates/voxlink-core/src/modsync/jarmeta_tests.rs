use super::jarmeta::*;
use std::collections::HashMap;

fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        let name_bytes = name.as_bytes();
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let crc = crc.sum();
        let size = data.len() as u32;
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn fabric_meta(json: &str) -> Vec<u8> {
    stored_zip(&[("fabric.mod.json", json.as_bytes())])
}

fn meta(sha1: &str, json: &str) -> (String, JarMeta) {
    (sha1.to_owned(), read_bytes(&fabric_meta(json)))
}

#[test]
fn fabric_meta_reads_env_provides_depends() {
    let m = read_bytes(&fabric_meta(
        r#"{"id":"contentmod","name":"Content Mod","version":"1.0","environment":"*",
            "provides":["aliasmod"],
            "depends":{"fabric-api":"*","libmod":">=1.0","minecraft":"1.21","java":">=21"}}"#,
    ));
    assert_eq!(m.mod_id, "contentmod");
    assert_eq!(m.name, "Content Mod");
    assert_eq!(m.version, "1.0");
    assert_eq!(m.kind, "fabric");
    assert_eq!(m.environment, "*");
    assert_eq!(m.provides, vec!["aliasmod"]);
    assert_eq!(m.depends, vec!["fabric-api", "libmod"]);
    assert!(m.required_on_guest());

    let client = read_bytes(&fabric_meta(r#"{"id":"hud","environment":"client"}"#));
    assert_eq!(client.environment, "client");
    assert!(client.required_on_guest());
    let server = read_bytes(&fabric_meta(r#"{"id":"srv","environment":"server"}"#));
    assert_eq!(server.environment, "server");
    assert!(!server.required_on_guest());
    let defaulted = read_bytes(&fabric_meta(r#"{"id":"dmod"}"#));
    assert_eq!(defaulted.environment, "*");
    assert!(defaulted.required_on_guest());
}

#[test]
fn required_closure_roots_deps_and_filters_sides() {
    let mut metas = HashMap::new();
    metas.extend([
        meta(
            "content",
            r#"{"id":"contentmod","environment":"*","depends":{"libmod":"*","fabric-api":"*"}}"#,
        ),
        meta(
            "lib",
            r#"{"id":"libmod","environment":"*","depends":{"subdep":"*"}}"#,
        ),
        meta("sub", r#"{"id":"subdep","environment":"*"}"#),
        meta("hud", r#"{"id":"hudmod","environment":"client"}"#),
        meta("srv", r#"{"id":"serverutil","environment":"server"}"#),
        meta(
            "provider",
            r#"{"id":"provider","environment":"*","provides":["virtual-alias"]}"#,
        ),
        meta(
            "needer",
            r#"{"id":"needer","environment":"*","depends":{"virtual-alias":"*"}}"#,
        ),
        meta(
            "ui",
            r#"{"id":"uiuser","environment":"*","depends":{"sidecar":"*"}}"#,
        ),
        meta("sidecar", r#"{"id":"sidecar","environment":"client"}"#),
        meta("opt", r#"{"id":"optmod","environment":"*"}"#),
    ]);
    // 无元数据 jar：空 Meta 也算根（fail-open 宁滥勿缺）
    metas.insert("nometa".to_owned(), JarMeta::default());
    // Forge/NeoForge 风格：metadata 不写 environment，根判定回退网络 client_side
    metas.insert(
        "forgeopt".to_owned(),
        JarMeta {
            mod_id: "forgeoptmod".to_owned(),
            kind: "forge".to_owned(),
            ..JarMeta::default()
        },
    );
    metas.insert(
        "forgereq".to_owned(),
        JarMeta {
            mod_id: "forgereqmod".to_owned(),
            kind: "forge".to_owned(),
            ..JarMeta::default()
        },
    );
    let empty_sides = HashMap::new();
    let selected = required_closure(&metas, &empty_sides);
    // client 端也是必装（宿主装了客户端就得装）；只排除明确 server-only
    for key in [
        "content", "lib", "sub", "hud", "provider", "needer", "ui", "sidecar", "nometa", "opt",
        "forgeopt", "forgereq",
    ] {
        assert!(selected.contains(key), "missing {key}: {selected:?}");
    }
    assert!(!selected.contains("srv"));
    assert_eq!(selected.len(), 12);

    // jar 内元数据优先：env=* 无视 MR optional；env=server 无视 MR required；
    // 仅 env 缺失（forgeopt/forgereq）才回退 MR client_side
    let sides = HashMap::from([
        ("opt".to_owned(), "optional".to_owned()),
        ("srv".to_owned(), "required".to_owned()),
        ("hud".to_owned(), "required".to_owned()),
        ("forgeopt".to_owned(), "optional".to_owned()),
        ("forgereq".to_owned(), "required".to_owned()),
    ]);
    let selected = required_closure(&metas, &sides);
    assert!(selected.contains("opt"), "jar env=* wins over MR optional");
    assert!(
        !selected.contains("srv"),
        "jar env=server wins over MR required"
    );
    assert!(selected.contains("hud"));
    assert!(
        selected.contains("forgereq"),
        "forge fallback required → root"
    );
    assert!(
        !selected.contains("forgeopt"),
        "forge fallback optional → not root"
    );
    assert_eq!(selected.len(), 11);

    // 无 environment 的 jar 回退 MR unsupported → 不进根
    let sides = HashMap::from([("forgereq".to_owned(), "unsupported".to_owned())]);
    let selected = required_closure(&metas, &sides);
    assert!(!selected.contains("forgereq"));
    assert!(selected.contains("forgeopt"));
}

#[test]
fn mixed_loader_forces_bridge_required() {
    let mut metas = HashMap::new();
    metas.extend([
        meta("fabricmod", r#"{"id":"fabmod","environment":"*"}"#),
        (
            "connector".to_owned(),
            JarMeta {
                mod_id: "connector".to_owned(),
                kind: "neoforge".to_owned(),
                depends: vec!["launchpad".to_owned()],
                ..JarMeta::default()
            },
        ),
        (
            "launchpad".to_owned(),
            JarMeta {
                mod_id: "launchpad".to_owned(),
                kind: "neoforge".to_owned(),
                ..JarMeta::default()
            },
        ),
        (
            "other".to_owned(),
            JarMeta {
                mod_id: "someopt".to_owned(),
                kind: "neoforge".to_owned(),
                ..JarMeta::default()
            },
        ),
    ]);
    let sides = HashMap::from([
        ("connector".to_owned(), "optional".to_owned()),
        ("launchpad".to_owned(), "optional".to_owned()),
        ("other".to_owned(), "optional".to_owned()),
    ]);
    let slugs = HashMap::from([("connector".to_owned(), "connector".to_owned())]);

    // NeoForge 宿主 + Fabric 格式 jar → 信雅互联强制入根，沿 depends 拉 launchpad
    let selected = required_closure_with_host(&metas, &sides, "neoforge", &slugs);
    assert!(selected.contains("connector"));
    assert!(selected.contains("launchpad"));
    assert!(selected.contains("fabricmod"));
    assert!(!selected.contains("other"));

    // 同为 NeoForge 宿主但没有 Fabric 格式 jar（无混装）→ connector 仍按 optional 排除
    let mut forge_only = HashMap::new();
    for key in ["connector", "launchpad", "other"] {
        forge_only.insert(key.to_owned(), metas.get(key).unwrap().clone());
    }
    let selected = required_closure_with_host(&forge_only, &sides, "neoforge", &slugs);
    assert!(!selected.contains("connector"));
    assert!(!selected.contains("launchpad"));

    // modId 读不出时按 MR slug 识别桥
    let mut slug_only = forge_only.clone();
    slug_only.remove("connector");
    slug_only.insert("unknownjar".to_owned(), JarMeta::default());
    let slugs2 = HashMap::from([("unknownjar".to_owned(), "connector".to_owned())]);
    let selected = required_closure_with_host(&slug_only, &sides, "neoforge", &slugs2);
    assert!(selected.contains("unknownjar"));

    // Fabric 宿主 + Forge 格式 jar → Kilt 强制入根
    let mut fabric_host = HashMap::new();
    fabric_host.insert(
        "forgejar".to_owned(),
        JarMeta {
            mod_id: "someforgemod".to_owned(),
            kind: "forge".to_owned(),
            ..JarMeta::default()
        },
    );
    fabric_host.insert(
        "kilt".to_owned(),
        JarMeta {
            mod_id: "kilt".to_owned(),
            kind: "fabric".to_owned(),
            ..JarMeta::default()
        },
    );
    let kilt_sides = HashMap::from([("kilt".to_owned(), "optional".to_owned())]);
    let selected = required_closure_with_host(&fabric_host, &kilt_sides, "fabric", &HashMap::new());
    assert!(selected.contains("kilt"));
    fabric_host.remove("forgejar");
    let selected = required_closure_with_host(&fabric_host, &kilt_sides, "fabric", &HashMap::new());
    assert!(!selected.contains("kilt"));
}

#[test]
fn quilt_meta_reads_depends_provides_env() {
    let raw = stored_zip(&[(
        "quilt.mod.json",
        br#"{"schema_version":1,"quilt_loader":{"id":"qmod","version":"1.0",
            "metadata":{"name":"Q Mod"},"environment":"*","provides":["qalias"],
            "depends":[{"id":"qdep"},{"id":"qopt","optional":true},"minecraft"]}}"#
            as &[u8],
    )]);
    let m = read_bytes(&raw);
    assert_eq!(m.mod_id, "qmod");
    assert_eq!(m.name, "Q Mod");
    assert_eq!(m.kind, "quilt");
    assert_eq!(m.environment, "*");
    assert_eq!(m.provides, vec!["qalias"]);
    assert_eq!(m.depends, vec!["qdep"]);
}

#[test]
fn forge_toml_reads_mods_dependencies_and_triple_quote() {
    let toml = "modLoader=\"javafml\" #mandatory\n\
        [[mods]] #mandatory\n\
        modId=\"fmod\" #mandatory\n\
        displayName=\"F Mod\"\n\
        version=\"1.0\"\n\
        description='''single line triple''' #mandatory\n\
        description2='''multi line\n\
        [[not.a.section]]\n\
        modId=\"fake\"\n\
        '''\n\
        [[dependencies.fmod]] #optional\n\
            modId=\"forge\" #mandatory\n\
            mandatory=true\n\
            side=\"BOTH\"\n\
        [[dependencies.fmod]]\n\
            modId=\"flib\"\n\
            mandatory=true\n\
            side=\"BOTH\"\n\
        [[dependencies.fmod]]\n\
            modId=\"fopt\"\n\
            mandatory=false\n\
            side=\"BOTH\"\n\
        [[dependencies.fmod]]\n\
            modId=\"fserver\"\n\
            mandatory=true\n\
            side=\"SERVER\"\n\
        [[dependencies.fmod]]\n\
            modId=\"fclient\" # trailing comment\n\
            mandatory=true\n\
            side=\"CLIENT\"\n";
    let raw = stored_zip(&[("META-INF/mods.toml", toml.as_bytes())]);
    let m = read_bytes(&raw);
    assert_eq!(m.mod_id, "fmod");
    assert_eq!(m.name, "F Mod");
    assert_eq!(m.kind, "forge");
    assert_eq!(m.environment, "");
    assert_eq!(m.depends, vec!["flib", "fclient"]);
    assert!(m.required_on_guest());
}

#[test]
fn neoforge_toml_reads_type_required_optional_and_server_side() {
    let toml = "modLoader=\"javafml\"\n\
        [[mods]]\n\
        modId=\"nmod\"\n\
        displayName=\"N Mod\"\n\
        [[dependencies.nmod]]\n\
            modId=\"neoforge\"\n\
            type=\"required\"\n\
            side=\"BOTH\"\n\
        [[dependencies.nmod]]\n\
            modId=\"minecraft\"\n\
            type=\"required\"\n\
            side=\"BOTH\"\n\
        [[dependencies.nmod]]\n\
            modId=\"nlib\"\n\
            type=\"required\"\n\
            side=\"BOTH\"\n\
        [[dependencies.nmod]]\n\
            modId=\"nopt\"\n\
            type=\"optional\"\n\
            side=\"BOTH\"\n\
        [[dependencies.nmod]]\n\
            modId=\"nserver\"\n\
            type=\"required\"\n\
            side=\"SERVER\"\n";
    let raw = stored_zip(&[("META-INF/neoforge.mods.toml", toml.as_bytes())]);
    let m = read_bytes(&raw);
    assert_eq!(m.mod_id, "nmod");
    assert_eq!(m.kind, "neoforge");
    assert_eq!(m.depends, vec!["nlib"]);
}

#[test]
fn mcmod_reads_client_side_only_and_legacy_dependencies() {
    let raw = stored_zip(&[(
        "mcmod.info",
        br#"[{"modid":"oldmod","name":"Old","version":"1.7","clientSideOnly":true,
            "dependencies":["Baubles@[1.5,)","required-after:forge","after:other","Thaumcraft"]}]"#
            as &[u8],
    )]);
    let m = read_bytes(&raw);
    assert_eq!(m.mod_id, "oldmod");
    assert_eq!(m.environment, "client");
    assert!(m.required_on_guest());
    assert_eq!(m.depends, vec!["baubles", "thaumcraft"]);
}

#[test]
fn garbage_bytes_fail_open_to_empty_meta() {
    let m = read_bytes(b"abc");
    assert!(m.is_empty());
    assert!(m.required_on_guest());
}
