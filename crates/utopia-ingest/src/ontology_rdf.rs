//! OWL / RDFS 文件的解析与**投影**。
//!
//! 分工按 0001 定的三层：本模块只做第二层（投影），第一层（原文保真进 blob）
//! 由调用方负责。**这里读不懂的东西不是错误，是"暂未投影"**——原文留着，
//! 将来补上消费者时重跑即可。
//!
//! 只解析，不推理：Oxigraph 那两个小解析器给出三元组，我们按名单挑走能用的。
//! 不引 horned-owl——推理机是 0002 的事，而且它读的是原文不是投影。

use std::collections::{BTreeMap, BTreeSet};

/// 投影出来的一个类。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OwlClass {
    pub iri: String,
    /// 从 IRI 派生的短标签（模型读写的令牌）；调用方负责去重加后缀
    pub key: String,
    pub label: String,
    /// `rdfs:comment` —— 承重字段，逐字进抽取提示词
    pub description: String,
    /// `rdfs:subClassOf` 的全部父类 IRI（多继承在这里是常态）
    pub parents: Vec<String>,
    /// `owl:disjointWith` 的对端 IRI。**两个方向都收**——公理是对称的,
    /// 而词表通常只写一遍
    pub disjoint_with: Vec<String>,
}

/// 投影出来的一个属性（对象属性 → 关系，数据属性 → 属性）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OwlProperty {
    pub iri: String,
    pub key: String,
    pub label: String,
    pub description: String,
    /// true = 走属性通道（字面值），false = 走关系通道。
    /// 来源有二：显式的 `owl:DatatypeProperty`，或者 range 全是数据类型
    pub is_datatype: bool,
    pub functional: bool,
    pub inverse_functional: bool,
    /// OWL 属性公理。一致性检查(0002 R0)的判定依据:没有它们,
    /// `A part_of B` 与 `B part_of A` 同时存在到底是矛盾还是正常,无从判起
    pub transitive: bool,
    pub symmetric: bool,
    pub asymmetric: bool,
    pub irreflexive: bool,
    /// `owl:inverseOf` 的对端 IRI。**只按写的方向收**——归一化（补上反向）
    /// 在读取公理时做（`reasoning::axioms`），那里绕不过去；
    /// 在这里补会让「本体自己写了什么」和「我们推出来的」分不开
    pub inverse_of: Option<String>,
    /// `rdfs:subPropertyOf` 的父属性 IRI。多写几条只留第一条——
    /// OWL 允许多父，而 R1 的规则一次只升一级，多父要另一套形状
    pub sub_property_of: Option<String>,
    /// `schema:supersededBy` 的对端 IRI：这条属性已经被另一条取代。schema.org 里
    /// `employees` 让位给 `employee`、`founders` 让位给 `founder`，两条都还在词表里。
    /// 不读这一位，两条都建成关系，抽取时精确 key 各自命中，一个关系永久分成两个（#560）
    pub superseded_by: Option<String>,
    pub domains: Vec<String>,
    pub ranges: Vec<String>,
    /// **多条 range 是并集还是交集**。`rdfs:range` 写多条是交集
    ///（"必须同时是两者"），`schema:rangeIncludes` 写多条是并集
    ///（"哪个都行"）。倒进同一个 Vec 而不记这一位，
    /// `author rangeIncludes Organization, Person` 就会被读成
    /// "必须既是组织又是人"，然后降级成 text——一条边就这么没了
    pub ranges_union: bool,
    /// `utopia:temporal` 的值：`state` / `event` / `eternal`（0031）。导出端早就写这一条，
    /// 导入端从前不读——一份本体自己说「这条关系是一个时刻」，导进来还是 `state`。
    /// 没写或写了别的值都是 `None`，落库时按 `state`；数据属性读了也不用
    pub temporal: Option<String>,
    /// `utopia:display` / `utopia:tones` 合成的展示声明（0077）：`None` 是文件没说；
    /// `Some({})` 是 `none`（文件明说清掉）；否则 `{"display": ..}`，有 tones 时再带 `"tones": ..`
    pub display: Option<serde_json::Value>,
    /// `utopia:unit` 说的单位（导出端写的那一条）：`None` 是文件没说。
    /// 导出端早就写这一条，导入端从前不读——导出的本体带着单位，重新导入就没了
    pub unit: Option<String>,
}

/// 一次解析的结果。`unprojected` 是**报告**不是错误——见模块文档。
#[derive(Debug, Default)]
pub struct OwlProjection {
    pub classes: Vec<OwlClass>,
    pub properties: Vec<OwlProperty>,
    /// 出现过但我们今天不消费的谓词 → 次数。给预览页"暂未投影"那一栏
    pub unprojected: BTreeMap<String, usize>,
    /// 三元组总数，让人对"这个文件有多大"有个数
    pub triples: usize,
    /// **这份文件自己声明为数据类型的那些 IRI** → 我们的四种之一。
    /// schema.org 把 Text/Number/Date… 声明成 `a rdfs:Class, schema:DataType`，
    /// 只看 `rdfs:Class` 会把它们当成实体类建出来（`text`、`boolean` 成了实体类型）
    pub vocab_datatypes: VocabDatatypes,
}

/// 词汇表自己声明的数据类型 IRI → 我们的四种（`text`/`number`/`date`/`bool`）。
pub type VocabDatatypes = BTreeMap<String, &'static str>;

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDFS: &str = "http://www.w3.org/2000/01/rdf-schema#";
const OWL: &str = "http://www.w3.org/2002/07/owl#";
/// 我们自己的注解命名空间，与导出端（`utopia-server::rdf`）同一个
const UTOPIA_NS: &str = "urn:utopia:ns:";

/// schema.org 自己那套 domain/range。**不是标准词汇**，所以写死在这里，
/// 但值得认：schema.org 及派生词汇表一个 `rdfs:domain` 都没有，
/// 不认这两个谓词就等于把它整个类型系统当成没看见——1600 多个属性
/// 会全变成无约束的关系。
/// 两种 scheme 都收：同一份词汇表的新旧版本分别用 https 与 http 发布。
const SCHEMA_NS: [&str; 2] = ["https://schema.org/", "http://schema.org/"];

/// 谓词/类是不是 schema.org 那个名字下的某一个。
fn is_schema(iri: &str, local: &str) -> bool {
    SCHEMA_NS.iter().any(|ns| {
        iri.len() == ns.len() + local.len() && iri.starts_with(ns) && iri.ends_with(local)
    })
}

/// SHACL。把约束写在形状上的本体（UCO 是一个，#923）同样几乎没有 `rdfs:domain`：
/// 属性形状 `sh:property [ sh:path p; sh:class C ]` 挂在节点形状上，节点形状作用于
/// 哪个类，p 就用在哪个类上。与 schema.org 的 `domainIncludes` 同一个道理——不认它，
/// 数据属性全都没有 domain，导入时整批跳过
const SH: &str = "http://www.w3.org/ns/shacl#";

/// 属性形状上的那三条（路径、类、数据类型）：主语是空节点的三元组只为它们留下
fn is_shape_detail(predicate: &str) -> bool {
    predicate
        .strip_prefix(SH)
        .is_some_and(|local| matches!(local, "path" | "class" | "datatype"))
}

/// 支持的输入格式。v1 只做这两个——Protégé 导出的绝大多数是它们，
/// OWL/XML 与 Manchester 语法刻意砍掉（见 0001 P2 的 "v1 砍掉"）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RdfFormat {
    Turtle,
    RdfXml,
}

impl RdfFormat {
    /// 扩展名是强信号，内容只在**明确矛盾**时推翻它。
    ///
    /// 曾经反过来（`.rdf` 探不到 XML 标志就退回 Turtle），结果 FOAF 的官方文件
    /// 一开头是几十行 `<!--` 注释、`<rdf:` 在嗅探窗口之外，于是被当成 Turtle
    /// 送进解析器，第一行就报 "Invalid IRI code point"。
    pub fn detect(filename: &str, bytes: &[u8]) -> Self {
        let lower = filename.to_ascii_lowercase();
        // Turtle 的指纹很硬：只有它以 @prefix / @base / PREFIX 开头
        let looks_turtle = {
            let head = &bytes[..bytes.len().min(4096)];
            let s = String::from_utf8_lossy(head);
            s.lines()
                .map(str::trim_start)
                .find(|l| !l.is_empty() && !l.starts_with('#'))
                .is_some_and(|l| {
                    l.starts_with("@prefix")
                        || l.starts_with("@base")
                        || l.starts_with("PREFIX")
                        || l.starts_with("BASE")
                })
        };
        if lower.ends_with(".ttl") || lower.ends_with(".turtle") || lower.ends_with(".n3") {
            return Self::Turtle;
        }
        if lower.ends_with(".rdf") || lower.ends_with(".owl") || lower.ends_with(".xml") {
            // .owl 两种编码都常见，所以内容说了算——但只有"确实像 Turtle"才推翻
            return if looks_turtle {
                Self::Turtle
            } else {
                Self::RdfXml
            };
        }
        if looks_turtle {
            Self::Turtle
        } else {
            Self::RdfXml
        }
    }
}

/// 三元组的中间形态：只留我们看得懂的部分。
struct Triple {
    subject: String,
    predicate: String,
    /// 宾语是 IRI 时为 Some
    object_iri: Option<String>,
    /// 宾语是字面量时为 Some(值, 语言标记)
    object_lit: Option<(String, Option<String>)>,
    /// 宾语是空节点时为 Some(`_:id`)。只有 SHACL 那一遍读它：`sh:property` 指向的属性
    /// 形状多是空节点。其余代码只看 `object_iri`，照旧看不见空节点
    object_node: Option<String>,
}

fn read_triples(bytes: &[u8], format: RdfFormat) -> anyhow::Result<Vec<Triple>> {
    use oxrdf::Term;
    let mut out = Vec::new();
    let mut push = |t: oxrdf::Triple| {
        let subject = match &t.subject {
            oxrdf::NamedOrBlankNode::NamedNode(n) => n.as_str().to_string(),
            // 属性形状多是空节点：它的路径、类、数据类型留给 SHACL 那一遍
            oxrdf::NamedOrBlankNode::BlankNode(b) if is_shape_detail(t.predicate.as_str()) => {
                format!("_:{}", b.as_str())
            }
            // 空节点是匿名类表达式（owl:Restriction 之类）——投影不碰它们，
            // 原文里留着等推理机
            oxrdf::NamedOrBlankNode::BlankNode(_) => return,
        };
        let (object_iri, object_lit) = match &t.object {
            Term::NamedNode(n) => (Some(n.as_str().to_string()), None),
            Term::Literal(l) => (
                None,
                Some((
                    l.value().to_string(),
                    l.language().map(|s| s.to_ascii_lowercase()),
                )),
            ),
            _ => (None, None),
        };
        let object_node = match &t.object {
            Term::BlankNode(b) => Some(format!("_:{}", b.as_str())),
            _ => None,
        };
        out.push(Triple {
            subject,
            predicate: t.predicate.as_str().to_string(),
            object_iri,
            object_lit,
            object_node,
        });
    };
    // **相对 IRI 需要 base 才能解析。** 从字节读没有文档 URL，而 Turtle 规范说
    // base 默认取文档自身的地址。给一个占位符：本体文件里的相对 IRI 几乎都是
    // 文档级元数据（PROV-O 的 `<#> a owl:Ontology`），我们不消费 owl:Ontology 节点，
    // 解析得过去就行。不给的话整个文件在第一个 `<#>` 上报
    // "No scheme found in an absolute IRI" 而全军覆没
    const BASE: &str = "urn:utopia:import";
    match format {
        RdfFormat::Turtle => {
            let p = oxttl::TurtleParser::new()
                .with_base_iri(BASE)
                .map_err(|e| anyhow::anyhow!("base IRI 无效：{e}"))?;
            for r in p.for_reader(bytes) {
                push(r?);
            }
        }
        RdfFormat::RdfXml => {
            let p = oxrdfxml::RdfXmlParser::new()
                .with_base_iri(BASE)
                .map_err(|e| anyhow::anyhow!("base IRI 无效：{e}"))?;
            for r in p.for_reader(bytes) {
                push(r?);
            }
        }
    }
    Ok(out)
}

/// 解析并投影。语言标记优先 `@en`/`@zh`，其次无标记，最后随便一个。
pub fn project(bytes: &[u8], format: RdfFormat) -> anyhow::Result<OwlProjection> {
    let triples = read_triples(bytes, format)?;
    let mut proj = OwlProjection {
        // 为属性形状留下的空节点三元组不算：这个数一直只数主语是 IRI 的那些
        triples: triples
            .iter()
            .filter(|t| !t.subject.starts_with("_:"))
            .count(),
        ..Default::default()
    };

    // 先分类：谁是类、谁是对象属性、谁是数据属性、谁带函数性标记
    let mut classes: BTreeSet<String> = BTreeSet::new();
    let mut obj_props: BTreeSet<String> = BTreeSet::new();
    let mut data_props: BTreeSet<String> = BTreeSet::new();
    let mut functional: BTreeSet<String> = BTreeSet::new();
    let mut inverse_functional: BTreeSet<String> = BTreeSet::new();
    let mut transitive: BTreeSet<String> = BTreeSet::new();
    let mut symmetric: BTreeSet<String> = BTreeSet::new();
    // 属性之间的两条关系（不是类型声明，所以单独收）
    let mut inverse_of: BTreeMap<String, String> = BTreeMap::new();
    let mut sub_property_of: BTreeMap<String, String> = BTreeMap::new();
    let mut superseded_by: BTreeMap<String, String> = BTreeMap::new();
    let mut asymmetric: BTreeSet<String> = BTreeSet::new();
    let mut irreflexive: BTreeSet<String> = BTreeSet::new();
    let mut plain_props: BTreeSet<String> = BTreeSet::new();
    let mut datatype_roots: BTreeSet<String> = BTreeSet::new();
    // 声明为 `sh:NodeShape` 的节点：同时是类的，按 SHACL 的隐式类目标作用于自己
    let mut node_shapes: BTreeSet<String> = BTreeSet::new();
    for t in &triples {
        if t.predicate != RDF_TYPE {
            continue;
        }
        let Some(o) = t.object_iri.as_deref() else {
            continue;
        };
        match o {
            x if x == format!("{OWL}Class") || x == format!("{RDFS}Class") => {
                classes.insert(t.subject.clone());
            }
            x if x == format!("{OWL}ObjectProperty") => {
                obj_props.insert(t.subject.clone());
            }
            x if x == format!("{OWL}DatatypeProperty") => {
                data_props.insert(t.subject.clone());
            }
            // rdf:Property **没说**是对象还是数据。跟显式 owl:ObjectProperty
            // 分开存：那个是"说了"，不该被 range 改判；这个是"没说"，
            // 下面按 range 定通道，range 也没有才兜底当关系
            "http://www.w3.org/1999/02/22-rdf-syntax-ns#Property" => {
                plain_props.insert(t.subject.clone());
            }
            x if x == format!("{OWL}FunctionalProperty") => {
                functional.insert(t.subject.clone());
            }
            x if x == format!("{OWL}InverseFunctionalProperty") => {
                inverse_functional.insert(t.subject.clone());
            }
            // 属性公理:R0 的一致性检查靠它们才谈得上判定。
            //
            // **五个随包词表只覆盖了其中一半**(TransitiveProperty 14 条、
            // SymmetricProperty 1 条,而 Asymmetric 与 Irreflexive 一条没有),
            // 但那五个只是冷启动的底座。这条线的终点是把**企业自己的本体**
            // 导进来(0001 开篇:FIBO、行业标准、Protégé 自建),那些里
            // 反对称与非自反是常见声明。按 OWL 收全,而不是按手上这几个包收。
            x if x == format!("{OWL}TransitiveProperty") => {
                transitive.insert(t.subject.clone());
            }
            x if x == format!("{OWL}SymmetricProperty") => {
                symmetric.insert(t.subject.clone());
            }
            x if x == format!("{OWL}AsymmetricProperty") => {
                asymmetric.insert(t.subject.clone());
            }
            x if x == format!("{OWL}IrreflexiveProperty") => {
                irreflexive.insert(t.subject.clone());
            }
            // 词汇表自报的数据类型。这里只收显式声明的那几个根，
            // 子类（Integer ⊂ Number、URL ⊂ Text）等父类图收完再往下传。
            // **标记类自己也收**：schema:DataType 的声明是 `a rdfs:Class`，
            // 不收就会剩下一个叫 data_type 的实体类型；顺带让
            // `rdfs:subClassOf schema:DataType` 这种写法也落进闭包
            x if is_schema(x, "DataType") => {
                datatype_roots.insert(t.subject.clone());
                datatype_roots.insert(x.to_string());
            }
            x if x == format!("{SH}NodeShape") => {
                node_shapes.insert(t.subject.clone());
            }
            _ => {}
        }
    }

    // 再收集标签、注释、父类、domain/range
    let mut labels: BTreeMap<String, Vec<(String, Option<String>)>> = BTreeMap::new();
    let mut comments: BTreeMap<String, Vec<(String, Option<String>)>> = BTreeMap::new();
    let mut parents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut disjoint: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut domains: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut ranges: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // rangeIncludes 用过的属性，它的 range 按并集读
    let mut union_ranged: BTreeSet<String> = BTreeSet::new();
    // `utopia:temporal` 说的时间语义；只认三个值
    let mut temporal: BTreeMap<String, String> = BTreeMap::new();
    let utopia_temporal = format!("{UTOPIA_NS}temporal");
    // `utopia:display` / `utopia:tones` 的全部字面值；合不合法要等知道属性种类才能判
    let mut displays: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut tones: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let utopia_display = format!("{UTOPIA_NS}display");
    let utopia_tones = format!("{UTOPIA_NS}tones");
    // `utopia:unit` 说的单位（导出端写的那一条）
    let mut units: BTreeMap<String, String> = BTreeMap::new();
    let utopia_unit = format!("{UTOPIA_NS}unit");
    let known = |p: &str| {
        p == RDF_TYPE
            || p == format!("{RDFS}label")
            || p == format!("{RDFS}comment")
            || p == format!("{RDFS}subClassOf")
            || p == format!("{RDFS}subPropertyOf")
            || p == format!("{RDFS}domain")
            || p == format!("{RDFS}range")
            || is_schema(p, "domainIncludes")
            || is_schema(p, "rangeIncludes")
            || p == format!("{OWL}disjointWith")
            || p == format!("{OWL}inverseOf")
            || is_schema(p, "supersededBy")
            // 形状那一遍读的五条（`shape_signatures`）
            || p.strip_prefix(SH).is_some_and(|local| {
                matches!(
                    local,
                    "targetClass" | "property" | "path" | "class" | "datatype"
                )
            })
    };
    for t in &triples {
        let p = t.predicate.as_str();
        // 导出端写的就是这三个字面值（0031）。别的值不猜：落到下面按谓词报告，落库按 `state`
        let declared_temporal = t
            .object_lit
            .as_ref()
            .map(|(v, _)| v.as_str())
            .filter(|v| p == utopia_temporal && matches!(*v, "state" | "event" | "eternal"));
        let literal = t.object_lit.as_ref().map(|(v, _)| v.as_str());
        if p == format!("{RDFS}label") {
            if let Some(l) = &t.object_lit {
                labels.entry(t.subject.clone()).or_default().push(l.clone());
            }
        } else if p == format!("{RDFS}comment") {
            if let Some(l) = &t.object_lit {
                comments
                    .entry(t.subject.clone())
                    .or_default()
                    .push(l.clone());
            }
        } else if p == format!("{OWL}disjointWith") {
            // **两个方向都记。** `owl:disjointWith` 是对称的,而词表通常只写一遍
            // (W3C Org 的 Role/Membership/Site/ChangeEvent 四者两两互斥,只写了六行)。
            // 只按写的方向存,查"A 与 B 互斥吗"就得看调用方碰巧从哪一头问
            if let Some(o) = &t.object_iri {
                disjoint
                    .entry(t.subject.clone())
                    .or_default()
                    .push(o.clone());
                disjoint
                    .entry(o.clone())
                    .or_default()
                    .push(t.subject.clone());
            }
        } else if p == format!("{OWL}inverseOf") {
            // **只按写的方向收。** OWL 里 `p owl:inverseOf q` 蕴含反向，
            // 而词表通常只写一遍。补反向是在读取公理时做的
            //（`reasoning::axioms`，那一处绕不过去）——在这里补会让
            // 「本体自己写了什么」和「我们推出来的」分不开，而 R0 有一条
            // `inverse_not_mutual` 检查恰恰要区分这两者
            if let Some(o) = &t.object_iri {
                inverse_of.entry(t.subject.clone()).or_insert(o.clone());
            }
        } else if is_schema(p, "supersededBy") {
            // 取代关系只在 schema.org 词表里出现；多写几条只留第一条
            if let Some(o) = &t.object_iri {
                superseded_by.entry(t.subject.clone()).or_insert(o.clone());
            }
        } else if p == format!("{RDFS}subPropertyOf") {
            // 从前这条只出现在 `known()` 白名单里——认得出、不报警、**然后扔掉**。
            // 导一份带 subPropertyOf 的本体进来，那部分信息当场消失且没有提示
            if let Some(o) = &t.object_iri {
                sub_property_of
                    .entry(t.subject.clone())
                    .or_insert(o.clone());
            }
        } else if p == format!("{RDFS}subClassOf") {
            if let Some(o) = &t.object_iri {
                parents
                    .entry(t.subject.clone())
                    .or_default()
                    .push(o.clone());
            }
        } else if p == format!("{RDFS}domain") {
            if let Some(o) = &t.object_iri {
                domains
                    .entry(t.subject.clone())
                    .or_default()
                    .push(o.clone());
            }
        } else if p == format!("{RDFS}range") {
            if let Some(o) = &t.object_iri {
                ranges.entry(t.subject.clone()).or_default().push(o.clone());
            }
        } else if is_schema(p, "domainIncludes") {
            // domainIncludes 是并集（"可以用在这些类型上"），而我们的 domain
            // 列表本来就是并集语义（签名 `person|organization`），直接进
            if let Some(o) = &t.object_iri {
                domains
                    .entry(t.subject.clone())
                    .or_default()
                    .push(o.clone());
            }
        } else if is_schema(p, "rangeIncludes") {
            if let Some(o) = &t.object_iri {
                ranges.entry(t.subject.clone()).or_default().push(o.clone());
                union_ranged.insert(t.subject.clone());
            }
        } else if let Some(v) = declared_temporal {
            temporal.entry(t.subject.clone()).or_insert(v.to_string());
        } else if let Some(v) = literal.filter(|_| p == utopia_display) {
            displays
                .entry(t.subject.clone())
                .or_default()
                .push(v.to_string());
        } else if let Some(v) = literal.filter(|_| p == utopia_tones) {
            tones
                .entry(t.subject.clone())
                .or_default()
                .push(v.to_string());
        } else if let Some(v) = literal.filter(|_| p == utopia_unit) {
            // 单位是一条字面值：空的不算（写了空的等于没说）
            let v = v.trim();
            if !v.is_empty() {
                units.entry(t.subject.clone()).or_insert(v.to_string());
            }
        } else if !known(p) {
            // 报告而不是丢弃：预览页要能说清"这个文件里还有什么我们没消费"
            *proj.unprojected.entry(p.to_string()).or_insert(0) += 1;
        }
    }

    // SHACL 形状补上属性自己没写的 domain / range（#923）。**只填空白**：显式的
    // `rdfs:domain` / `rdfs:range`（和 schema.org 那两个）说了的，形状不改
    let (shape_domains, shape_ranges) = shape_signatures(&triples, &classes, &node_shapes);
    for (p, ds) in shape_domains {
        domains.entry(p).or_insert_with(|| ds.into_iter().collect());
    }
    for (p, rs) in shape_ranges {
        if let std::collections::btree_map::Entry::Vacant(e) = ranges.entry(p) {
            // 几个类上各自约束成不同的类型，是「哪个都行」，与 rangeIncludes 同理
            if rs.len() > 1 {
                union_ranged.insert(e.key().clone());
            }
            e.insert(rs.into_iter().collect());
        }
    }

    // 数据类型闭包：根是显式 `a schema:DataType` 的那几个，子类沿 subClassOf
    // 往下传（Integer ⊂ Number、URL ⊂ Text）。
    // **哪些 IRI 是数据类型由文件自己说**，写死的只有"这个数据类型算我们四种里的
    // 哪一种"——那一半是命名约定，RDF 里推不出来
    let mut datatype_classes = datatype_roots.clone();
    loop {
        let grown: Vec<String> = parents
            .iter()
            .filter(|(child, ps)| {
                !datatype_classes.contains(*child)
                    && ps.iter().any(|p| datatype_classes.contains(p))
            })
            .map(|(child, _)| child.clone())
            .collect();
        if grown.is_empty() {
            break;
        }
        datatype_classes.extend(grown);
    }
    for iri in &datatype_classes {
        if let Some(dt) = name_datatype(iri, &parents, &datatype_classes) {
            proj.vocab_datatypes.insert(iri.clone(), dt);
        }
    }

    let home = home_namespace(
        classes
            .iter()
            .chain(obj_props.iter())
            .chain(data_props.iter())
            .map(String::as_str),
    )
    .unwrap_or_default();
    for iri in &classes {
        // **数据类型不是实体类型。** schema:Text 声明的是
        // `a rdfs:Class, schema:DataType`，只看前半截就会建出叫
        // `text`、`number`、`boolean` 的实体类型来
        if datatype_classes.contains(iri) {
            continue;
        }
        // **光秃秃的外来声明不是这份词表的类。** schema.org 的 dump 里写着
        // `snomed:105590001 a rdfs:Class .`——它只是某个 owl:equivalentClass 的对象：
        // 没有标签、没有父类、没有任何属性指向它，命名空间也不是 schema.org 的。
        // 建出来就是八个数字排在类列表最前面（#286）。这份词表对它一个字都没说，
        // 所以不建，记进"未投影"让预览页说得出它去了哪儿。本命名空间的裸声明
        // 照建：小词表常常只写 `a owl:Class`，那是它自己的类
        let bare = !labels.contains_key(iri)
            && !comments.contains_key(iri)
            && parents.get(iri).is_none_or(|p| p.is_empty())
            && !domains.values().any(|ds| ds.contains(iri))
            && !ranges.values().any(|rs| rs.contains(iri));
        if bare && namespace_of(iri) != home {
            *proj
                .unprojected
                .entry("bare class declared outside the vocabulary's own namespace".to_string())
                .or_insert(0) += 1;
            continue;
        }
        // 先取真正的 label：编号式 IRI 的 key 要从它派生（#324）。
        // 词汇表没给 label 时退回局部名，那也正是 key 的来源，行为不变
        let declared_label = pick_lang(labels.get(iri));
        proj.classes.push(OwlClass {
            key: key_from_iri_or_label(iri, declared_label.as_deref()),
            label: declared_label.unwrap_or_else(|| local_name(iri).to_string()),
            description: pick_lang(comments.get(iri)).unwrap_or_default(),
            parents: parents.get(iri).cloned().unwrap_or_default(),
            disjoint_with: {
                // 去重:两个方向都收之后,词表若两边都写过就会重复
                let mut d = disjoint.get(iri).cloned().unwrap_or_default();
                d.sort();
                d.dedup();
                d
            },
            iri: iri.clone(),
        });
    }
    // **并集去重，不是两个集合首尾相接**：词汇表常把同一个属性既声明为
    // rdf:Property 又声明为 owl:DatatypeProperty（FOAF 的 name、age、nick… 都这样），
    // 两个集合各收一次，chain 就会把它吐两遍。分类看 data_props 就够了。
    let all_props: BTreeSet<&String> = obj_props
        .iter()
        .chain(data_props.iter())
        .chain(plain_props.iter())
        .collect();
    let (mut accepted_displays, mut accepted_tones) = (0, 0);
    for iri in all_props {
        let rs = ranges.get(iri).cloned().unwrap_or_default();
        // 走属性通道还是关系通道。显式声明说了算；没说的看 range：
        // **全是数据类型才算属性**。并集里只要有一个类就走关系——
        // `address` 的 range 是 `PostalAddress|Text`，判成属性就把那条边
        // 永久丢了，而关系总能给一个新实体起名字。富的那一侧可回退，
        // 穷的那一侧回不去
        let is_datatype = if data_props.contains(iri) {
            true
        } else if obj_props.contains(iri) {
            false
        } else {
            !rs.is_empty() && rs.iter().all(|r| datatype_classes.contains(r))
        };
        let (display, shown_taken, tones_taken) = if is_datatype {
            declared_display(
                displays.get(iri).map_or(&[][..], Vec::as_slice),
                tones.get(iri).map_or(&[][..], Vec::as_slice),
            )
        } else {
            (None, 0, 0)
        };
        accepted_displays += shown_taken;
        accepted_tones += tones_taken;
        let declared_label = pick_lang(labels.get(iri));
        proj.properties.push(OwlProperty {
            key: key_from_iri_or_label(iri, declared_label.as_deref()),
            label: declared_label.unwrap_or_else(|| local_name(iri).replace('_', " ").to_string()),
            description: pick_lang(comments.get(iri)).unwrap_or_default(),
            is_datatype,
            functional: functional.contains(iri),
            inverse_functional: inverse_functional.contains(iri),
            transitive: transitive.contains(iri),
            symmetric: symmetric.contains(iri),
            asymmetric: asymmetric.contains(iri),
            inverse_of: inverse_of.get(iri).cloned(),
            sub_property_of: sub_property_of.get(iri).cloned(),
            superseded_by: superseded_by.get(iri).cloned(),
            irreflexive: irreflexive.contains(iri),
            domains: domains.get(iri).cloned().unwrap_or_default(),
            ranges: rs,
            ranges_union: union_ranged.contains(iri),
            temporal: temporal.get(iri).cloned(),
            display,
            unit: units.get(iri).cloned(),
            iri: iri.clone(),
        });
    }
    for (predicate, collected, accepted) in [
        (utopia_display, &displays, accepted_displays),
        (utopia_tones, &tones, accepted_tones),
    ] {
        let rejected = collected.values().map(Vec::len).sum::<usize>() - accepted;
        if rejected > 0 {
            *proj.unprojected.entry(predicate).or_insert(0) += rejected;
        }
    }
    order_by_home_namespace(&mut proj);
    Ok(proj)
}

const DISPLAY_VALUES: [&str; 6] = ["title", "status", "span_start", "span_end", "link", "key"];
const TONE_VALUES: [&str; 3] = ["ok", "warn", "danger"];

/// `value=tone,..` 归一：去空白，重复的键留第一个；任何一对不合法整条作废
fn normalized_tones(literal: &str) -> Option<String> {
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    for pair in literal.split(',') {
        let (value, tone) = pair.split_once('=')?;
        let (value, tone) = (value.trim(), tone.trim());
        if value.is_empty() || !TONE_VALUES.contains(&tone) {
            return None;
        }
        if !pairs.iter().any(|(seen, _)| *seen == value) {
            pairs.push((value, tone));
        }
    }
    Some(
        pairs
            .iter()
            .map(|(value, tone)| format!("{value}={tone}"))
            .collect::<Vec<_>>()
            .join(","),
    )
}

/// 数据类型属性的展示声明，加上接受了几条 display / tones 三元组
/// （第一条合法的生效，其余合法的静默吞掉）
fn declared_display(
    shown: &[String],
    tones: &[String],
) -> (Option<serde_json::Value>, usize, usize) {
    let valid_shown: Vec<&str> = shown
        .iter()
        .map(String::as_str)
        .filter(|v| *v == "none" || DISPLAY_VALUES.contains(v))
        .collect();
    let Some(&first) = valid_shown.first() else {
        return (None, 0, 0);
    };
    if first == "none" {
        return (Some(serde_json::json!({})), valid_shown.len(), 0);
    }
    let valid_tones: Vec<String> = match first {
        "status" => tones.iter().filter_map(|t| normalized_tones(t)).collect(),
        _ => Vec::new(),
    };
    let value = match valid_tones.first() {
        Some(tone_map) => serde_json::json!({"display": first, "tones": tone_map}),
        None => serde_json::json!({"display": first}),
    };
    (Some(value), valid_shown.len(), valid_tones.len())
}

/// 属性 IRI → 形状给它的 domain 或 range（去重、有序，重导入结果一样）
type ShapeSignatures = BTreeMap<String, BTreeSet<String>>;

/// SHACL 形状说的 domain 与 range（#923）。
///
/// `节点形状 sh:property 属性形状`：属性形状的 `sh:path` 是哪个属性，节点形状作用的
/// 类就是它的 domain，属性形状上的 `sh:class` / `sh:datatype` 就是它的 range。同一个
/// 属性约束在几个类上，domain 是这几个类的并集——与 `domainIncludes` 同一个读法。
///
/// 节点形状作用于哪些类：`sh:targetClass`，加上 SHACL 的隐式类目标——一个节点既是
/// 类又是 `sh:NodeShape`，就作用于它自己（UCO 两样都写）。不读的几种，各有理由：
/// - `sh:targetSubjectsOf` / `sh:targetObjectsOf` 说的是「用了某个属性的节点」，不是
///   一个类；
/// - 路径只认一个 IRI：逆向、序列路径是空节点，说的不是这个属性自己的 domain；
/// - `sh:or` 里的备选类型、`sh:node` 指向的形状，是另一层结构，原文里留着
fn shape_signatures(
    triples: &[Triple],
    classes: &BTreeSet<String>,
    node_shapes: &BTreeSet<String>,
) -> (ShapeSignatures, ShapeSignatures) {
    let mut targets: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for shape in node_shapes.intersection(classes) {
        targets
            .entry(shape.as_str())
            .or_default()
            .insert(shape.as_str());
    }
    // 节点形状 → 它的属性形状；属性形状 → 路径；属性形状 → 类或数据类型
    let mut members: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut paths: BTreeMap<&str, &str> = BTreeMap::new();
    let mut values: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for t in triples {
        let Some(local) = t.predicate.strip_prefix(SH) else {
            continue;
        };
        let object = t.object_iri.as_deref();
        match local {
            "targetClass" => {
                if let Some(class) = object {
                    targets.entry(t.subject.as_str()).or_default().insert(class);
                }
            }
            "property" => {
                if let Some(member) = object.or(t.object_node.as_deref()) {
                    members.entry(t.subject.as_str()).or_default().push(member);
                }
            }
            "path" => {
                if let Some(path) = object {
                    paths.entry(t.subject.as_str()).or_insert(path);
                }
            }
            "class" | "datatype" => {
                if let Some(value) = object {
                    values.entry(t.subject.as_str()).or_default().push(value);
                }
            }
            _ => {}
        }
    }
    let mut domains = ShapeSignatures::new();
    let mut ranges = ShapeSignatures::new();
    for (shape, shape_members) in &members {
        let Some(on) = targets.get(shape) else {
            continue;
        };
        for member in shape_members {
            let Some(property) = paths.get(member) else {
                continue;
            };
            domains
                .entry(property.to_string())
                .or_default()
                .extend(on.iter().map(|c| c.to_string()));
            if let Some(vs) = values.get(member) {
                ranges
                    .entry(property.to_string())
                    .or_default()
                    .extend(vs.iter().map(|v| v.to_string()));
            }
        }
    }
    (domains, ranges)
}

/// 把**这份文件自己的**词汇表排到前面。
///
/// 撞 key 时调用方是先到先得（`owl_import::plan` 里那个 `claimed`），而"先"
/// 此前来自 IRI 的字典序——于是 `http://` 排在 `https://` 前面，被引用的
/// 小词汇表系统性地压过主词汇表。schema.org 那份文件里合了 50 个命名空间，
/// 主词汇表声明了其中 94% 的词，却输掉了 141 场撞车里的 114 场：
/// `location` 输给 OMG Commons、`country` 输给 unece.org、
/// `organization` 输给 purl.org。丢的正是最该用的那批词。
///
/// 判据是**声明得最多的那个命名空间就是文件的主人**——不认 schema.org
/// 这个名字，任何词汇表都适用。同数时取字典序小的，保证可重复。
fn order_by_home_namespace(proj: &mut OwlProjection) {
    let Some(home) = home_namespace(
        proj.classes
            .iter()
            .map(|c| c.iri.as_str())
            .chain(proj.properties.iter().map(|p| p.iri.as_str())),
    ) else {
        return;
    };
    // 稳定排序：只把主词汇表提到前面，其余保持原有的字典序
    proj.classes.sort_by_key(|c| namespace_of(&c.iri) != home);
    proj.properties
        .sort_by_key(|p| namespace_of(&p.iri) != home);
}

/// 一批 IRI 里声明得最多的命名空间，即"这份文件的主人"。
///
/// max_by_key 取的是最后一个最大值，而 BTreeMap 按 key 升序——
/// 于是同数时拿到字典序最大的那个。要的是最小的，所以自己比
fn home_namespace<'a>(iris: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for iri in iris {
        *counts.entry(namespace_of(iri)).or_insert(0) += 1;
    }
    counts
        .into_iter()
        .fold(None::<(&str, usize)>, |best, (ns, n)| match best {
            Some((_, bn)) if bn >= n => best,
            _ => Some((ns, n)),
        })
        .map(|(ns, _)| ns.to_string())
}

/// IRI 去掉局部名剩下的那段（含结尾的 `#` 或 `/`）。
fn namespace_of(iri: &str) -> &str {
    match iri.rfind(['#', '/']) {
        Some(i) => &iri[..=i],
        None => iri,
    }
}

/// 数据类型 IRI → 我们的四种。自身叫得上名就用自身，否则沿 `rdfs:subClassOf`
/// 上溯（Integer → Number、URL → Text）。
///
/// 叫不上名的返回 `None`——比如 `schema:Time`，它只有时刻没有日期，
/// 跟 `xsd:time` 同样待遇：由 [`map_range`] 走 [`RangeMapping::Degraded`]，
/// 按 text 建**并报告**。
fn name_datatype(
    iri: &str,
    parents: &BTreeMap<String, Vec<String>>,
    datatypes: &BTreeSet<String>,
) -> Option<&'static str> {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut stack: Vec<&str> = vec![iri];
    while let Some(cur) = stack.pop() {
        if !seen.insert(cur) {
            continue;
        }
        if let Some(dt) = well_known_datatype(cur) {
            return Some(dt);
        }
        // 只沿数据类型往上走：数据类型的父类可能是普通的 rdfs:Class
        //（schema:DataType ⊂ rdfs:Class），越过去就走进整个类层次了
        for p in parents.get(cur).into_iter().flatten() {
            if datatypes.contains(p) {
                stack.push(p);
            }
        }
    }
    None
}

/// 写死的那一半：数据类型的**名字**对应我们哪一种。
///
/// 这从 RDF 里推不出来——文件说得出"Integer 是个数据类型"，
/// 说不出"它是数字不是日期"。表里只放根，子类靠 subClassOf 上溯够到。
///
/// 这里按局部名匹配是安全的，跟 [`datatype_of`] 那条"必须按完整 IRI 匹配"
/// 不冲突：能走到这儿的 IRI，是**这份文件自己**声明成数据类型的，
/// 一个文件说 "Date 是数据类型" 就不会同时拿 Date 当实体类。
fn well_known_datatype(iri: &str) -> Option<&'static str> {
    [
        ("Text", "text"),
        ("Number", "number"),
        ("Date", "date"),
        ("DateTime", "date"),
        ("Boolean", "bool"),
    ]
    .into_iter()
    .find(|(local, _)| is_schema(iri, local))
    .map(|(_, dt)| dt)
}

/// 多语言标签里挑一个：优先 en / zh，其次无语言标记，最后第一个。
fn pick_lang(vals: Option<&Vec<(String, Option<String>)>>) -> Option<String> {
    let vals = vals?;
    for want in ["en", "zh"] {
        if let Some((v, _)) = vals
            .iter()
            .find(|(_, l)| l.as_deref().is_some_and(|l| l.starts_with(want)))
        {
            return Some(v.clone());
        }
    }
    vals.iter()
        .find(|(_, l)| l.is_none())
        .or_else(|| vals.first())
        .map(|(v, _)| v.clone())
}

/// IRI 的局部名：最后一个 `#`、`/` 或 `:` 之后的部分。
///
/// `:` 是为 URN 加的：我们自己的导出把页面上建的类铸成
/// `urn:utopia:kb:{kb}:class:{key}`，里面没有 `#` 也没有 `/`。只按那两个切，整条 URN
/// 都成了局部名，截到 40 个字符后每个 key 都是同一个 `urn_utopia_kb_…` 前缀，
/// 导出的文件再导进空库就全撞了（#1592）。http IRI 的 `:` 都在最后一个 `/` 之前，不受影响
pub fn local_name(iri: &str) -> &str {
    iri.rsplit(['#', '/', ':']).next().unwrap_or(iri)
}

/// 局部名是不是**纯编号**——`BFO_0000144`、`CHEBI_15377`、`GO_0008150` 这种。
///
/// OBO 系的词汇表（OBO Foundry 两百余个，覆盖生命科学、制造、医疗）把标识放在
/// IRI 里、把意思放在 `rdfs:label` 里。照 IRI 派生出来的 `bfo_0000144` 不含任何
/// 信息，而 key 正是抽取时递给模型的那份类清单——模型认不出它，这个类就永远
/// 不会有实体落进去，且导入是「成功」的，坏了也看不出来（#324）。
///
/// 判据卡得窄：**字母前缀 + 一个分隔符 + 至少三位数字**。schema.org 里那些带
/// 数字却有意义的名字都不满足——`gtin12`、`sha256`、`percentile10` 没有分隔符，
/// `emissionsCO2` 数字不在末尾，`3DModel` 压根不是这个形状。
fn is_opaque_local_name(local: &str) -> bool {
    let Some(pos) = local.rfind(['_', '-']) else {
        return false;
    };
    let (prefix, digits) = (&local[..pos], &local[pos + 1..]);
    !prefix.is_empty()
        && prefix.chars().all(|c| c.is_ascii_alphabetic())
        && digits.len() >= 3
        && digits.chars().all(|c| c.is_ascii_digit())
}

/// 派生 key：局部名是纯编号且词汇表给了 label 时用 label，否则用局部名。
/// 局部名派生不出 key 的（`ex:公司` 一个 ASCII 字母都没有）也改用 label。
///
/// **IRI 始终是身份**，这里只换那个给模型读的标签，所以重导入、对齐、
/// `e_by_iri` 的认领都不受影响。
pub fn key_from_iri_or_label(iri: &str, label: Option<&str>) -> String {
    let from_iri = key_from_iri(iri);
    match label {
        Some(l)
            if (from_iri.is_empty() || is_opaque_local_name(local_name(iri)))
                && !l.trim().is_empty() =>
        {
            to_key(l)
        }
        _ => from_iri,
    }
}

/// 从 IRI 派生 key。**IRI 是身份，key 是给模型读的标签**（见 0001 P2）：
/// 只允许 `[a-z0-9_]`、最长 40，所以 IRI 本身进不去。
/// 驼峰拆成下划线：`hasEmployee` → `has_employee`。
pub fn key_from_iri(iri: &str) -> String {
    to_key(local_name(iri))
}

/// 一段文本 → key 的字符规则：驼峰断词，非字母数字并成一个下划线，截断 40。
fn to_key(local: &str) -> String {
    let mut out = String::with_capacity(local.len() + 4);
    let mut prev_lower = false;
    for c in local.chars() {
        if c.is_ascii_uppercase() {
            if prev_lower && !out.is_empty() {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
            prev_lower = false;
        } else if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_lower = true;
        } else if !out.ends_with('_') && !out.is_empty() {
            out.push('_');
            prev_lower = false;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out.chars().take(40).collect()
}

const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
const RDF_NS: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

/// `rdfs:range` 映射到我们的四种 datatype 的结果。**三路，不是两路**。
#[derive(Debug, Clone, PartialEq)]
pub enum RangeMapping {
    /// 能映射到 `text` / `number` / `date` / `bool`
    Datatype(&'static str),
    /// 压根没写 range：词汇表没做任何声明，只知道是字面量。
    /// `text` 是诚实的超集（它接受任何字符串，从不拦），所以建、并在预览里列出
    Absent,
    /// 写了 range，值是**短的可读字面量**，但我们的四种类型表达不了它
    ///（`time` 没有年、`duration` 是时长不是时点）。按 `text` 建**并报告**：
    /// 只丢了排序语义，值还在；跳过则是这条知识彻底不会被捕获，那更糟
    Degraded(String),
    /// 写了 range，而**抽取器永远不可能从散文里读出这个值**：二进制块、
    /// XML 片段、XML 内部标识。跳过它保护不了任何数据（本来就不会有值），
    /// 省掉的是提示词——每个属性都是抽取提示词里的一行，每个文本块付一遍
    Unusable(String),
}

/// 数据属性的 `rdfs:range` → datatype。
///
/// 按**完整 IRI** 匹配而不是局部名：自定义词汇表完全可能有个叫 `date` 的类，
/// 按尾巴匹配会把它当成 `xsd:date`。
///
/// 多条 range 一律 [`RangeMapping::Degraded`]——RDFS 里那是**交集**语义
///（"必须同时是两者"），几乎总是建模笔误，但规范如此，不猜。
pub fn map_range(ranges: &[String]) -> RangeMapping {
    resolve_range(ranges, false, &VocabDatatypes::new())
}

/// 按属性**自己的** range 语义来解。
///
/// `rdfs:range` 写多条是交集，`schema:rangeIncludes` 写多条是并集，两者都落在
/// 同一个 `ranges` 里——不看 [`OwlProperty::ranges_union`] 这一位就会把
/// `author rangeIncludes Organization, Person` 读成"必须既是组织又是人"。
pub fn map_range_of(p: &OwlProperty, vocab: &VocabDatatypes) -> RangeMapping {
    resolve_range(&p.ranges, p.ranges_union, vocab)
}

fn resolve_range(ranges: &[String], union: bool, vocab: &VocabDatatypes) -> RangeMapping {
    // 词汇表自报的数据类型先查（schema:Text → text），查不到再走 xsd/owl 那套标准的
    let named = |iri: &String| vocab.get(iri).copied().or_else(|| datatype_of(iri));
    match ranges {
        [] => RangeMapping::Absent,
        [one] => match named(one) {
            Some(dt) => RangeMapping::Datatype(dt),
            None if unusable(one) => RangeMapping::Unusable(one.clone()),
            None => RangeMapping::Degraded(one.clone()),
        },
        many if union => {
            // 并集：全指向同一种就是那一种（Text ∪ URL 都是 text）。
            // 不一致则降级成 text 并报告——text 是任意并集的诚实上界
            let dts: Vec<Option<&'static str>> = many.iter().map(named).collect();
            match dts[0] {
                Some(dt) if dts.iter().all(|d| *d == Some(dt)) => RangeMapping::Datatype(dt),
                _ if many.iter().all(|r| unusable(r)) => RangeMapping::Unusable(many.join(" ∪ ")),
                _ => RangeMapping::Degraded(many.join(" ∪ ")),
            }
        }
        // rdfs:range 写多条是交集语义，不猜类型——但值仍是字面量，所以按 text 建
        many => RangeMapping::Degraded(many.join(" ∩ ")),
    }
}

/// 抽取器不可能从散文里读出来的那些：二进制块与 XML 内部管道。
///
/// 判据不是"这个值该不该存"——属性值本来就存在图谱里（走 `facts.object_value`，
/// 证据、时态、审阅全套）。判据是**会不会有值**：「门店每天 9:00 开门」里有
/// `09:00`，而一张 base64 平面图不会出现在散文里；就算文档里真有一段 base64，
/// 把它当成事实抽出来也是错的。
///
/// `hexBinary` 不在此列：名字里有 binary，写出来却是一串十六进制数字，散文里带的是
/// 哈希、内存地址、标志位这类值（「该文件的 SHA-256 为 9f86d0…」），抽成事实是对的。
/// UCO 有 12 个属性是它（#1001 的评审）。
///
/// **其余一律降级成 text**——一个抽得出来的值，宁可类型糙一点也别让它没处可去。
fn unusable(iri: &str) -> bool {
    if let Some(local) = iri.strip_prefix(XSD) {
        return matches!(
            local,
            "base64Binary"
                | "QName"
                | "NOTATION"
                | "ID"
                | "IDREF"
                | "IDREFS"
                | "ENTITY"
                | "ENTITIES"
        );
    }
    if let Some(local) = iri.strip_prefix(RDF_NS) {
        return local == "XMLLiteral";
    }
    false
}

fn datatype_of(iri: &str) -> Option<&'static str> {
    if let Some(local) = iri.strip_prefix(XSD) {
        return match local {
            // 有界与无符号变体全部收进 number：区别在取值范围，不在语义
            "decimal" | "integer" | "int" | "long" | "short" | "byte" | "nonNegativeInteger"
            | "positiveInteger" | "nonPositiveInteger" | "negativeInteger" | "unsignedLong"
            | "unsignedInt" | "unsignedShort" | "unsignedByte" | "double" | "float" => {
                Some("number")
            }
            // 我们的日期格式本就是 YYYY[-MM[-DD]]，逐级可省，所以 gYear / gYearMonth 装得下
            "date" | "dateTime" | "dateTimeStamp" | "gYear" | "gYearMonth" => Some("date"),
            "boolean" => Some("bool"),
            // hexBinary 的写法就是十六进制数字：哈希、地址、标志位，照原样存成文本不丢东西
            "string" | "normalizedString" | "token" | "language" | "Name" | "NCName"
            | "NMTOKEN" | "anyURI" | "hexBinary" => Some("text"),
            // time / gMonth / gDay / gMonthDay 缺年，duration 系列是时长不是时点 ——
            // 落到 None，再由 unusable() 分流：它们是可读字面量，降级成 text；
            // base64 块与 XML 内部标识才是真的不收
            _ => None,
        };
    }
    if let Some(local) = iri.strip_prefix(RDF_NS) {
        // XMLLiteral 是 XML 片段，不收
        return matches!(local, "PlainLiteral" | "langString").then_some("text");
    }
    if let Some(local) = iri.strip_prefix(RDFS) {
        return (local == "Literal").then_some("text");
    }
    if let Some(local) = iri.strip_prefix(OWL) {
        return matches!(local, "real" | "rational").then_some("number");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_maps_every_numeric_variant() {
        for local in [
            "decimal",
            "integer",
            "int",
            "long",
            "short",
            "byte",
            "nonNegativeInteger",
            "positiveInteger",
            "nonPositiveInteger",
            "negativeInteger",
            "unsignedLong",
            "unsignedInt",
            "unsignedShort",
            "unsignedByte",
            "double",
            "float",
        ] {
            assert_eq!(
                map_range(&[format!("{XSD}{local}")]),
                RangeMapping::Datatype("number"),
                "{local}"
            );
        }
        // owl:real / owl:rational 也在 OWL 2 的 datatype map 里
        assert_eq!(
            map_range(&[format!("{OWL}rational")]),
            RangeMapping::Datatype("number")
        );
    }

    /// 我们的日期格式是 YYYY[-MM[-DD]]，逐级可省，所以只缺低位的 g 类型装得下
    #[test]
    fn partial_dates_fit_only_when_the_year_is_there() {
        for local in ["date", "dateTime", "dateTimeStamp", "gYear", "gYearMonth"] {
            assert_eq!(
                map_range(&[format!("{XSD}{local}")]),
                RangeMapping::Datatype("date"),
                "{local}"
            );
        }
        // 缺年的进不了 date —— 但它们是可读字面量，降级成 text 而不是丢掉
        for local in ["gMonth", "gDay", "gMonthDay", "time"] {
            assert!(
                matches!(
                    map_range(&[format!("{XSD}{local}")]),
                    RangeMapping::Degraded(_)
                ),
                "{local} 该降级成 text，不该丢"
            );
        }
    }

    /// 分界不是"能不能精确映射"，而是**"这个取值该不该进图谱"**。
    /// 存得下的一律留下来——类型糙一点，好过这条知识彻底不被捕获。
    #[test]
    fn a_value_we_can_store_is_kept_even_when_we_cannot_type_it() {
        // 没写 range：没有声明可丢，text 是诚实的超集
        assert_eq!(map_range(&[]), RangeMapping::Absent);
        // 写了但表达不了：时长是可读字面量，降级成 text 并报告
        assert!(matches!(
            map_range(&[format!("{XSD}duration")]),
            RangeMapping::Degraded(_)
        ));
        // 十六进制写出来的值：哈希、地址、标志位。它是一个值，照原样存成文本
        assert_eq!(
            map_range(&[format!("{XSD}hexBinary")]),
            RangeMapping::Datatype("text")
        );
        // 取值本就不该进图谱：base64 块、XML 片段与 XML 内部标识，这才是真的跳过
        for unusable in [
            format!("{XSD}base64Binary"),
            format!("{RDF_NS}XMLLiteral"),
            format!("{XSD}QName"),
        ] {
            assert!(
                matches!(
                    map_range(std::slice::from_ref(&unusable)),
                    RangeMapping::Unusable(_)
                ),
                "{unusable}"
            );
        }
    }

    /// 多条 range 在 RDFS 里是**交集**（"必须同时是两者"），不是并集。
    /// 几乎总是建模笔误，但规范如此 —— 不猜。
    #[test]
    fn several_ranges_are_an_intersection_we_refuse_to_guess() {
        let m = map_range(&[format!("{XSD}string"), format!("{XSD}integer")]);
        match m {
            // 交集不猜类型，但值仍是字面量，所以按 text 落下来
            RangeMapping::Degraded(s) => assert!(s.contains('∩')),
            other => panic!("多条 range 不该被精确映射: {other:?}"),
        }
    }

    /// 按完整 IRI 匹配：自定义词汇表里叫 date 的**类**不是 xsd:date
    #[test]
    fn a_class_that_happens_to_be_called_date_is_not_a_date() {
        assert!(matches!(
            map_range(&["http://acme.example/hr#date".into()]),
            RangeMapping::Degraded(_)
        ));
    }

    const TTL: &str = r#"
        @prefix owl: <http://www.w3.org/2002/07/owl#> .
        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
        @prefix ex: <http://acme.example/hr#> .

        ex:Employee a owl:Class ;
            rdfs:label "Employee"@en ;
            rdfs:label "员工"@zh ;
            rdfs:comment "A person on the payroll."@en ;
            rdfs:subClassOf ex:Person .
        ex:Person a owl:Class ; rdfs:label "Person" .
        ex:hasManager a owl:ObjectProperty, owl:FunctionalProperty ;
            rdfs:label "has manager" ;
            rdfs:domain ex:Employee ;
            rdfs:range ex:Person .
        ex:salary a owl:DatatypeProperty ; rdfs:domain ex:Employee .
        ex:Employee owl:disjointWith ex:Contractor .
        ex:Employee owl:equivalentClass ex:Staff .
    "#;

    #[test]
    fn projects_classes_properties_and_reports_the_rest() {
        let p = project(TTL.as_bytes(), RdfFormat::Turtle).unwrap();
        let emp = p.classes.iter().find(|c| c.key == "employee").unwrap();
        // 多语言标签取 en 优先
        assert_eq!(emp.label, "Employee");
        assert_eq!(emp.description, "A person on the payroll.");
        assert_eq!(emp.parents, vec!["http://acme.example/hr#Person"]);

        let mgr = p
            .properties
            .iter()
            .find(|x| x.key == "has_manager")
            .unwrap();
        assert!(mgr.functional && !mgr.is_datatype);
        assert_eq!(mgr.ranges, vec!["http://acme.example/hr#Person"]);

        let sal = p.properties.iter().find(|x| x.key == "salary").unwrap();
        assert!(sal.is_datatype);

        // 消费不了的公理进报告，不是丢弃也不是报错。
        //
        // `disjointWith` 曾经在这份名单上,现在被消费了(它是一致性检查的判定
        // 依据)——所以这里改用一个仍然消费不了的公理来守这条性质本身
        assert!(p
            .unprojected
            .contains_key("http://www.w3.org/2002/07/owl#equivalentClass"));
    }

    /// schema.org 把 `snomed:105590001 a rdfs:Class .` 这种 equivalentClass 的对象
    /// 也声明成了类：没标签、没父类、没属性、不在自家命名空间。不建，但记账；
    /// 自家命名空间里同样光秃秃的类照建
    #[test]
    fn a_bare_class_from_another_namespace_is_reported_not_projected() {
        let ttl = r#"
            @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
            @prefix owl: <http://www.w3.org/2002/07/owl#> .
            @prefix ex: <http://acme.example/hr#> .
            @prefix snomed: <http://purl.bioontology.org/ontology/SNOMEDCT/> .
            ex:Employee a owl:Class ; rdfs:label "Employee" ; owl:equivalentClass snomed:105590001 .
            ex:Person a owl:Class ; rdfs:label "Person" .
            ex:Contractor a owl:Class .
            snomed:105590001 a rdfs:Class .
        "#;
        let p = project(ttl.as_bytes(), RdfFormat::Turtle).unwrap();
        let keys: Vec<&str> = p.classes.iter().map(|c| c.key.as_str()).collect();
        assert!(keys.contains(&"employee") && keys.contains(&"person"));
        assert!(
            keys.contains(&"contractor"),
            "自家的裸声明是自己的类：{keys:?}"
        );
        assert!(
            !keys.iter().any(|k| k.chars().all(|c| c.is_ascii_digit())),
            "{keys:?}"
        );
        assert_eq!(
            p.unprojected
                .get("bare class declared outside the vocabulary's own namespace"),
            Some(&1)
        );
    }

    #[test]
    fn detects_rdfxml_that_opens_with_comments() {
        // FOAF 的官方文件就长这样：几十行 <!-- --> 之后才见 <rdf:RDF>。
        // 早先版本嗅不到 XML 标志就退回 Turtle，结果第一行就解析失败
        let head = b"<!-- This is the FOAF vocabulary, expressed using RDFS and OWL. -->\n\
                     <!-- padding padding padding padding padding padding padding -->\n";
        assert_eq!(RdfFormat::detect("index.rdf", head), RdfFormat::RdfXml);
        // 反过来：.owl 里放 Turtle 也常见，内容说了算
        assert_eq!(
            RdfFormat::detect("x.owl", b"@prefix owl: <http://x#> .\n"),
            RdfFormat::Turtle
        );
        // 注释开头的 Turtle 同样认得出（# 行先跳过）
        assert_eq!(
            RdfFormat::detect("x", b"# a note\n\n@base <http://x> .\n"),
            RdfFormat::Turtle
        );
    }

    #[test]
    fn key_derives_from_the_iri_local_name() {
        assert_eq!(key_from_iri("http://x/hr#hasEmployee"), "has_employee");
        assert_eq!(key_from_iri("http://x/ns/Person"), "person");
        assert_eq!(key_from_iri("http://x#HTTP_Server"), "http_server");
    }

    /// 我们自己导出的 URN 取最后一段（#1592）：从前整条 URN 都是局部名，
    /// 截到 40 个字符后每个类、关系、属性的 key 都一样
    #[test]
    fn a_urn_takes_its_key_from_the_last_segment() {
        let kb = "urn:utopia:kb:01a06dc4-f40a-7013-b09f-1b499e2e7441";
        assert_eq!(key_from_iri(&format!("{kb}:class:concept")), "concept");
        assert_eq!(key_from_iri(&format!("{kb}:class:work_item")), "work_item");
        assert_eq!(
            key_from_iri(&format!("{kb}:relation:belongs_to")),
            "belongs_to"
        );
        assert_eq!(local_name(&format!("{kb}:class:domain")), "domain");
    }

    /// 编号式 IRI 的 key 改从 label 来（#324）。这些词汇表把标识放在 IRI、
    /// 把意思放在 label 里，照 IRI 派生出的 key 递给模型等于没给。
    #[test]
    fn an_opaque_iri_takes_its_key_from_the_label() {
        let k = |iri, label| key_from_iri_or_label(iri, Some(label));
        assert_eq!(
            k(
                "http://purl.obolibrary.org/obo/BFO_0000144",
                "process profile"
            ),
            "process_profile"
        );
        assert_eq!(
            k("http://purl.obolibrary.org/obo/CHEBI_15377", "water"),
            "water"
        );
        assert_eq!(
            k(
                "http://purl.obolibrary.org/obo/GO_0008150",
                "biological process"
            ),
            "biological_process"
        );
        // 没有 label 就没得选，退回 IRI——总比没有强，身份仍在 IRI 上
        assert_eq!(
            key_from_iri_or_label("http://purl.obolibrary.org/obo/BFO_0000144", None),
            "bfo_0000144"
        );
        // 空 label 同样不算数
        assert_eq!(
            k("http://purl.obolibrary.org/obo/BFO_0000144", "   "),
            "bfo_0000144"
        );
    }

    /// 判据必须窄。schema.org 里带数字的名字都有意义，一个都不能被改写——
    /// 有 label 的类占绝大多数，判据一宽就是整个词汇表的 key 全被换掉。
    #[test]
    fn a_meaningful_name_keeps_its_key_even_with_digits() {
        let k = |iri, label| key_from_iri_or_label(iri, Some(label));
        // 数字紧跟字母，没有分隔符
        assert_eq!(k("https://schema.org/gtin12", "GTIN-12"), "gtin12");
        assert_eq!(k("https://schema.org/sha256", "sha256"), "sha256");
        assert_eq!(
            k("https://schema.org/percentile10", "percentile 10"),
            "percentile10"
        );
        // 数字不在末尾
        assert_eq!(
            k("https://schema.org/emissionsCO2", "emissions CO2"),
            "emissions_co2"
        );
        // 分隔符后面不是数字
        assert_eq!(k("http://x#HTTP_Server", "HTTP server"), "http_server");
        // 数字不足三位：可能是有意义的编号（v2、Q1），不当编号处理
        assert_eq!(k("http://x#part_12", "part twelve"), "part_12");
    }

    /// 中文写的 IRI 派生不出 key：有英文 label 就用它，不然每个类都是空 key，导入整个被拒
    #[test]
    fn a_chinese_iri_takes_its_key_from_the_label() {
        let ttl = r#"
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <http://example.cn/onto#> .

ex:公司 a owl:Class ; rdfs:label "Company"@en, "公司"@zh .
ex:人员 a owl:Class ; rdfs:label "Person"@en, "人员"@zh .
ex:注册资本 a owl:DatatypeProperty ; rdfs:label "registered capital"@en ;
    rdfs:domain ex:公司 ; rdfs:range xsd:decimal .
"#;
        let p = project(ttl.as_bytes(), RdfFormat::Turtle).unwrap();
        let mut keys: Vec<&str> = p.classes.iter().map(|c| c.key.as_str()).collect();
        keys.sort();
        assert_eq!(keys, ["company", "person"]);
        assert_eq!(p.properties[0].key, "registered_capital");
        // 没有 label 的仍退回局部名
        assert_eq!(key_from_iri_or_label("http://x#Company", None), "company");
    }

    /// schema.org 那一套的最小复刻：数据类型自报家门，属性用
    /// domainIncludes / rangeIncludes，全部只声明成 rdf:Property。
    const SCHEMA_ISH: &str = r#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix schema: <https://schema.org/> .

schema:DataType a rdfs:Class .
schema:Text a rdfs:Class, schema:DataType .
schema:Number a rdfs:Class, schema:DataType .
schema:Date a rdfs:Class, schema:DataType .
schema:Time a rdfs:Class, schema:DataType .
schema:URL a rdfs:Class ; rdfs:subClassOf schema:Text .
schema:Integer a rdfs:Class ; rdfs:subClassOf schema:Number .

schema:Organization a rdfs:Class ; rdfs:label "Organization" .
schema:Person a rdfs:Class ; rdfs:label "Person" .
schema:PostalAddress a rdfs:Class ; rdfs:label "PostalAddress" .

schema:foundingDate a rdf:Property ;
    schema:domainIncludes schema:Organization ;
    schema:rangeIncludes schema:Date .
schema:author a rdf:Property ;
    schema:domainIncludes schema:Organization ;
    schema:rangeIncludes schema:Organization, schema:Person .
schema:address a rdf:Property ;
    schema:domainIncludes schema:Organization ;
    schema:rangeIncludes schema:PostalAddress, schema:Text .
schema:homepage a rdf:Property ;
    schema:domainIncludes schema:Person ;
    schema:rangeIncludes schema:Text, schema:URL .
schema:opens a rdf:Property ;
    schema:domainIncludes schema:Organization ;
    schema:rangeIncludes schema:Time .
schema:knows a rdf:Property ;
    schema:domainIncludes schema:Person .
"#;

    fn schema_ish() -> OwlProjection {
        project(SCHEMA_ISH.as_bytes(), RdfFormat::Turtle).unwrap()
    }

    fn prop<'a>(p: &'a OwlProjection, key: &str) -> &'a OwlProperty {
        p.properties.iter().find(|x| x.key == key).unwrap()
    }

    #[test]
    fn schema_org_datatypes_are_not_entity_types() {
        let p = schema_ish();
        let keys: Vec<&str> = p.classes.iter().map(|c| c.key.as_str()).collect();
        // Text / Number / Date / Time 声明的是 `a rdfs:Class, schema:DataType`，
        // 只看前半截就会建出叫 text、number 的实体类型来
        for gone in [
            "text",
            "number",
            "date",
            "time",
            "url",
            "integer",
            "data_type",
        ] {
            assert!(!keys.contains(&gone), "{gone} 不该是实体类型：{keys:?}");
        }
        assert!(keys.contains(&"organization") && keys.contains(&"person"));
    }

    #[test]
    fn domain_includes_feeds_the_signature() {
        let p = schema_ish();
        // 不认 schema:domainIncludes 的话这里是空的，签名就成了 (* → *)
        assert_eq!(
            prop(&p, "founding_date").domains,
            vec!["https://schema.org/Organization".to_string()]
        );
    }

    #[test]
    fn a_union_range_of_classes_stays_a_relation() {
        let p = schema_ish();
        // rangeIncludes Organization, Person —— 并集，两个都是类
        assert!(!prop(&p, "author").is_datatype);
        // rangeIncludes PostalAddress, Text —— schema.org 的常见写法，
        // Text 是"懒得建实体就写个字符串"。判成属性就把这条边永久丢了
        assert!(!prop(&p, "address").is_datatype);
    }

    #[test]
    fn a_union_range_of_datatypes_becomes_an_attribute() {
        let p = schema_ish();
        let fd = prop(&p, "founding_date");
        assert!(fd.is_datatype);
        assert_eq!(
            map_range_of(fd, &p.vocab_datatypes),
            RangeMapping::Datatype("date")
        );
        // Text ∪ URL：URL ⊂ Text，两个都解到 text，所以不用降级也不用报告
        let hp = prop(&p, "homepage");
        assert!(hp.is_datatype);
        assert_eq!(
            map_range_of(hp, &p.vocab_datatypes),
            RangeMapping::Datatype("text")
        );
    }

    #[test]
    fn a_union_is_not_an_intersection() {
        let p = schema_ish();
        // 这是整件事最容易错的一步：两个 range 倒进同一个 Vec 之后，
        // 不看 ranges_union 就会当成 rdfs:range 的交集语义
        assert!(prop(&p, "author").ranges_union);
        assert_eq!(prop(&p, "author").ranges.len(), 2);
        // 而 rdfs:range 写两条仍然是交集
        assert!(matches!(
            map_range(&[format!("{XSD}string"), format!("{XSD}integer")]),
            RangeMapping::Degraded(ref s) if s.contains('∩')
        ));
    }

    #[test]
    fn an_unnamed_datatype_degrades_and_is_reported() {
        let p = schema_ish();
        // schema:Time 只有时刻没有日期，跟 xsd:time 一个待遇：是数据类型
        //（所以走属性通道、不当实体类型），但叫不上名 → 按 text 建**并报告**
        let o = prop(&p, "opens");
        assert!(o.is_datatype);
        assert!(matches!(
            map_range_of(o, &p.vocab_datatypes),
            RangeMapping::Degraded(ref s) if s.ends_with("Time")
        ));
    }

    #[test]
    fn a_bare_rdf_property_without_range_is_still_a_relation() {
        let p = schema_ish();
        // 没有 range 就没有判据，兜底仍是关系——宾语是 IRI 的远多于字面值
        let k = prop(&p, "knows");
        assert!(!k.is_datatype);
        assert!(k.ranges.is_empty());
    }

    #[test]
    fn schema_predicates_are_consumed_not_reported_as_unprojected() {
        let p = schema_ish();
        // 认了就不该再出现在"暂未投影"里，否则预览页会说
        // "还有 2312 条 domainIncludes 没消费"，而其实消费了
        for consumed in ["domainIncludes", "rangeIncludes"] {
            assert!(
                !p.unprojected.keys().any(|k| k.ends_with(consumed)),
                "{consumed} 应已消费：{:?}",
                p.unprojected
            );
        }
    }

    /// 一份文件里合了两个词汇表，主词汇表的 IRI 用 https、被引用的用 http——
    /// 字典序下 http 在前，主词汇表就输了。这是 schema.org 那份文件的形状。
    const TWO_VOCABS: &str = r#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix home: <https://home.example/> .
@prefix cited: <http://cited.example/> .

home:Location a rdfs:Class ; rdfs:label "Location" .
home:Country a rdfs:Class ; rdfs:label "Country" .
home:Person a rdfs:Class ; rdfs:label "Person" .
home:Organization a rdfs:Class ; rdfs:label "Organization" .
cited:Location a rdfs:Class ; rdfs:label "Location (cited)" .

home:worksAt a rdf:Property ; rdfs:label "worksAt" .
home:knows a rdf:Property ; rdfs:label "knows" .
cited:worksAt a rdf:Property ; rdfs:label "worksAt (cited)" .
"#;

    #[test]
    fn the_files_own_vocabulary_wins_a_key_collision() {
        let p = project(TWO_VOCABS.as_bytes(), RdfFormat::Turtle).unwrap();
        // 撞车由调用方先到先得地裁决，所以顺序就是裁决。
        // 主词汇表声明得最多，它必须排在前面——否则 `http://` < `https://`
        // 这条字典序会让被引用的词汇表赢走 location、country、organization
        let first_location = p.classes.iter().find(|c| c.key == "location").unwrap();
        assert!(
            first_location.iri.starts_with("https://home.example/"),
            "输给了 {}",
            first_location.iri
        );
        let first_works = p.properties.iter().find(|x| x.key == "works_at").unwrap();
        assert!(first_works.iri.starts_with("https://home.example/"));
    }
}

#[cfg(test)]
mod axioms {
    use super::*;

    /// OWL 的属性公理与类互斥都要投影出来——它们是一致性检查（0002 R0）的**判定
    /// 依据**。没有它们，`A part_of B` 与 `B part_of A` 同时成立到底是矛盾还是
    /// 正常，无从判起：`alias_of` 双向是对的，`produces` 双向几乎肯定是错的，
    /// 而区分这两者的东西只能来自本体。
    const AX: &str = r#"
        @prefix owl: <http://www.w3.org/2002/07/owl#> .
        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
        @prefix ex: <http://acme.example/ax#> .

        ex:Person a owl:Class ; owl:disjointWith ex:Organization .
        ex:Organization a owl:Class .
        ex:Document a owl:Class .

        ex:partOf   a owl:ObjectProperty, owl:TransitiveProperty, owl:AsymmetricProperty .
        ex:aliasOf  a owl:ObjectProperty, owl:SymmetricProperty .
        ex:reportsTo a owl:ObjectProperty, owl:IrreflexiveProperty .
        ex:plain    a owl:ObjectProperty .
    "#;

    fn proj() -> OwlProjection {
        project(AX.as_bytes(), RdfFormat::Turtle).unwrap()
    }

    #[test]
    fn property_axioms_survive_the_projection() {
        let p = proj();
        let by = |k: &str| p.properties.iter().find(|x| x.key == k).unwrap().clone();

        let part_of = by("part_of");
        assert!(part_of.transitive, "TransitiveProperty 要落到属性上");
        assert!(part_of.asymmetric, "AsymmetricProperty 同上");
        assert!(!part_of.symmetric);

        assert!(
            by("alias_of").symmetric,
            "对称属性双向出现是正确的，不是矛盾"
        );
        assert!(by("reports_to").irreflexive, "非自反：自己汇报给自己是矛盾");

        // 没声明的一律为假——**默认不是"未知"而是"没这条公理"**。
        // OWL 是开放世界，但一致性检查只能按写下来的判：没写就是没有依据，
        // 而没有依据时不报矛盾，比猜一个公理出来安全
        let plain = by("plain");
        assert!(!plain.transitive && !plain.symmetric);
        assert!(!plain.asymmetric && !plain.irreflexive);
    }

    /// **两个方向都要有。** 词表通常只写一遍（W3C Org 把四个类两两互斥写成六行），
    /// 只按书写方向存，查"A 与 B 互斥吗"就取决于调用方碰巧从哪一头问。
    #[test]
    fn disjointness_is_recorded_from_both_ends() {
        let p = proj();
        let d = |k: &str| {
            p.classes
                .iter()
                .find(|c| c.key == k)
                .unwrap()
                .disjoint_with
                .clone()
        };
        assert_eq!(d("person"), vec!["http://acme.example/ax#Organization"]);
        assert_eq!(d("organization"), vec!["http://acme.example/ax#Person"]);
        assert!(d("document").is_empty(), "没声明互斥的类不该凭空多出来");
    }
}

/// 拿**真包**验一遍,而不只是夹具。
///
/// 先例在 `pack_alignment::against_real_packs`:那一版靠真包抓出了四个凭记忆
/// 写错的 IRI。夹具只能证明"我写的 Turtle 我自己解析得了",真包能证明
/// "官方文件里那些写法我们接得住"——两者不是一回事。
#[cfg(test)]
mod against_real_packs {
    use super::*;
    use std::io::Read;

    fn load(name: &str) -> Vec<u8> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../utopia-server/packs/");
        let f = std::fs::File::open(format!("{path}{name}")).expect("包文件在");
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(f)
            .read_to_end(&mut out)
            .expect("解压");
        out
    }

    /// W3C Org 把 Organization / Role / Membership / Site / ChangeEvent 五者两两
    /// 互斥,官方文件里每对只写一次。**五个类每个都该看到四个对端**——只按书写
    /// 方向存的话,先被写到的那几个会缺对端,而缺哪个取决于文件里的行序。
    ///
    /// (写这条断言时我按 grep 目测数成了"四者",真包当场纠正:`Organization`
    /// 也在互斥集里。夹具证明不了这种事。)
    #[test]
    fn w3c_org_declares_four_mutually_disjoint_classes() {
        let p = project(&load("w3c-org.ttl.gz"), RdfFormat::Turtle).unwrap();
        for key in ["organization", "role", "membership", "site", "change_event"] {
            let c = p
                .classes
                .iter()
                .find(|c| c.key == key)
                .unwrap_or_else(|| panic!("{key} 该被投影出来"));
            assert_eq!(
                c.disjoint_with.len(),
                4,
                "{key} 该与另外四个互斥,实得 {:?}",
                c.disjoint_with
            );
        }
    }

    /// IOF Core 引用 BFO,而 BFO 的 IRI 是编号(`.../obo/BFO_0000144`)。
    /// 照 IRI 派生的 `bfo_0000144` 递给模型等于没递——那个类会永远空着,
    /// 而导入是「成功」的(#324)。这里钉的是**真包里那一个**:
    /// 它的 `rdfs:label` 写着 "process profile"。
    ///
    /// 同时钉住反面:schema.org 那些带数字却有意义的 key 一个都不能被改写。
    /// 判据一宽,受影响的就不是一个类而是整个词汇表——它的类几乎都有 label。
    #[test]
    fn an_opaque_iri_in_a_real_pack_reads_from_its_label() {
        let p = project(&load("iof-core.rdf.gz"), RdfFormat::RdfXml).unwrap();
        let c = p
            .classes
            .iter()
            .find(|c| c.label == "process profile")
            .expect("IOF Core 里那个 BFO 类该被投影出来");
        assert_eq!(c.key, "process_profile", "编号式 IRI 该改用 label 派生 key");
        assert!(
            !p.classes.iter().any(|c| c.key.starts_with("bfo_0")),
            "不该再有编号形态的 key，实得 {:?}",
            p.classes
                .iter()
                .map(|c| &c.key)
                .filter(|k| k.starts_with("bfo_0"))
                .collect::<Vec<_>>()
        );

        let s = project(&load("schema-org.ttl.gz"), RdfFormat::Turtle).unwrap();
        for key in ["gtin12", "gtin13", "sha256", "emissions_co2"] {
            assert!(
                s.properties.iter().any(|x| x.key == key),
                "{key} 是有意义的名字，不该被当成编号改写"
            );
        }
    }

    /// IOF Core 声明了一批传递属性(before/after/occursDuring…)。
    /// 这是 R0 环检测唯一有真实依据的地方
    #[test]
    fn iof_core_declares_transitive_properties() {
        let p = project(&load("iof-core.rdf.gz"), RdfFormat::RdfXml).unwrap();
        let n = p.properties.iter().filter(|x| x.transitive).count();
        assert!(n >= 8, "IOF 该有一批传递属性,实得 {n}");
    }

    /// FOAF 的 Person ⊥ Organization / Document —— **最常撞的那一对**。
    /// `classify_type_drift` 里那张手写表(person vs organization 判 Disjoint)
    /// 想表达的就是它,注释里也写着"公理落库后这张表应改从本体读"
    #[test]
    fn foaf_says_a_person_is_not_an_organization() {
        let p = project(&load("foaf.rdf.gz"), RdfFormat::RdfXml).unwrap();
        let person = p
            .classes
            .iter()
            .find(|c| c.key == "person")
            .expect("foaf:Person");
        assert!(
            person
                .disjoint_with
                .iter()
                .any(|d| d.ends_with("Organization")),
            "foaf:Person 该与 Organization 互斥,实得 {:?}",
            person.disjoint_with
        );
    }
}

#[cfg(test)]
mod property_axiom_tests {
    use super::*;

    /// `schema:supersededBy` 要被读出来：让位的属性带着它让给了谁
    #[test]
    fn a_superseded_property_names_its_successor() {
        let ttl = r#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix schema: <https://schema.org/> .
schema:Organization a rdfs:Class ; rdfs:label "Organization" .
schema:Person a rdfs:Class ; rdfs:label "Person" .
schema:employee a rdf:Property ; rdfs:label "employee" ;
    schema:domainIncludes schema:Organization ; schema:rangeIncludes schema:Person .
schema:employees a rdf:Property ; rdfs:label "employees" ;
    schema:domainIncludes schema:Organization ; schema:rangeIncludes schema:Person ;
    schema:supersededBy schema:employee .
"#;
        let p = project(ttl.as_bytes(), RdfFormat::Turtle).expect("解析");
        let by = |k: &str| {
            p.properties
                .iter()
                .find(|x| x.key == k)
                .unwrap_or_else(|| panic!("没有 {k}"))
        };
        assert_eq!(
            by("employees").superseded_by.as_deref(),
            Some("https://schema.org/employee")
        );
        assert!(by("employee").superseded_by.is_none());
        assert!(
            !p.unprojected.keys().any(|k| k.contains("supersededBy")),
            "认了就不该再算进「暂未投影」"
        );
    }

    /// `owl:inverseOf` 与 `rdfs:subPropertyOf` 要被读出来。
    ///
    /// 从前 `subPropertyOf` 只出现在 `known()` 白名单里——认得出、不报警、
    /// **然后扔掉**；`inverseOf` 连白名单都没进，被算进「暂未投影」。
    /// 两种都是导一份本体进来，那部分信息当场消失。
    #[test]
    fn the_two_property_relations_survive_projection() {
        let ttl = include_str!("../tests/inverse_and_sub.ttl");
        let p = project(ttl.as_bytes(), RdfFormat::Turtle).expect("解析");
        let by = |k: &str| {
            p.properties
                .iter()
                .find(|x| x.key == k)
                .unwrap_or_else(|| panic!("没有 {k}"))
        };
        assert_eq!(
            by("employs").inverse_of.as_deref(),
            Some("http://example.org/worksAt"),
            "**逆要按写的方向收**——补反向是读取公理时的事"
        );
        assert_eq!(
            by("ceo_of").sub_property_of.as_deref(),
            Some("http://example.org/worksAt")
        );
        // 反方向没写，就该是空的：本体写了什么与我们推了什么要分得开，
        // R0 的 inverse_not_mutual 检查靠这个区分
        assert!(
            by("works_at").inverse_of.is_none(),
            "没写的方向不该在导入时被补上"
        );
        assert!(
            !p.unprojected.keys().any(|k| k.contains("inverseOf")),
            "**认了就不该再算进「暂未投影」**"
        );
    }

    /// `utopia:temporal` 要被读出来（0031）。导出端一直写它，导入端从前不读：
    /// 一份本体自己说「这条关系是一个时刻」，导进来还是 `state`，#1242 的那条
    /// 「非 state 的关系不经模型就能绑」对它永远不成立。
    #[test]
    fn a_property_annotated_with_utopia_temporal_keeps_the_value_it_declared() {
        let ttl = r#"
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix utopia: <urn:utopia:ns:> .
@prefix ex: <http://example.org/> .

ex:Person a owl:Class .
ex:attended a owl:ObjectProperty ; rdfs:label "attended" ; utopia:temporal "event" .
ex:born_of a owl:ObjectProperty ; rdfs:label "born of" ; utopia:temporal "eternal" .
ex:works_at a owl:ObjectProperty ; rdfs:label "works at" .
ex:met a owl:ObjectProperty ; rdfs:label "met" ; utopia:temporal "sometimes" .
"#;
        let p = project(ttl.as_bytes(), RdfFormat::Turtle).expect("解析");
        let by = |k: &str| {
            p.properties
                .iter()
                .find(|x| x.key == k)
                .unwrap_or_else(|| panic!("没有 {k}"))
        };
        assert_eq!(by("attended").temporal.as_deref(), Some("event"));
        assert_eq!(by("born_of").temporal.as_deref(), Some("eternal"));
        assert_eq!(
            by("works_at").temporal,
            None,
            "没写就是没写，落库再按 state"
        );
        // 三个值以外的不猜：留空并按谓词报告出来，只有 `met` 那一条，预览页能说清它没进来
        assert_eq!(by("met").temporal, None);
        assert_eq!(p.unprojected.get("urn:utopia:ns:temporal"), Some(&1));
    }

    /// `utopia:unit` 要被读出来。**导出端早就写这一条**，导入端从前不读——
    /// 导出的本体带着单位，重新导入就没了
    #[test]
    fn a_property_annotated_with_utopia_unit_keeps_the_value_it_declared() {
        let ttl = r#"
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix utopia: <urn:utopia:ns:> .
@prefix ex: <http://example.org/> .

ex:Revenue a owl:Class .
ex:revenue a owl:DatatypeProperty ; rdfs:label "revenue" ; utopia:unit "USD millions" .
ex:headcount a owl:DatatypeProperty ; rdfs:label "headcount" .
ex:blank a owl:DatatypeProperty ; rdfs:label "blank" ; utopia:unit "   " .
"#;
        let p = project(ttl.as_bytes(), RdfFormat::Turtle).expect("解析");
        let by = |k: &str| {
            p.properties
                .iter()
                .find(|x| x.key == k)
                .unwrap_or_else(|| panic!("没有 {k}"))
        };
        assert_eq!(by("revenue").unit.as_deref(), Some("USD millions"));
        // 没写就是没写
        assert_eq!(by("headcount").unit, None);
        // 写了空的等于没说
        assert_eq!(by("blank").unit, None);
        // 读过了就不该再报「暂未投影」
        assert!(!p.unprojected.contains_key("urn:utopia:ns:unit"));
    }

    /// `utopia:display` / `utopia:tones` 要被读出来（0077）。
    #[test]
    fn a_datatype_property_keeps_the_display_it_declares() {
        let ttl = r#"
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix utopia: <urn:utopia:ns:> .
@prefix ex: <http://example.org/> .

ex:Person a owl:Class .
ex:verdict a owl:DatatypeProperty ; rdfs:label "verdict" ; utopia:display "status" ; utopia:tones "passed=ok,failed=danger" .
ex:homepage a owl:DatatypeProperty ; rdfs:label "homepage" ; utopia:display "link" .
ex:nickname a owl:DatatypeProperty ; rdfs:label "nickname" .
ex:cleared a owl:DatatypeProperty ; rdfs:label "cleared" ; utopia:display "none" .
"#;
        let p = project(ttl.as_bytes(), RdfFormat::Turtle).expect("解析");
        let by = |k: &str| {
            p.properties
                .iter()
                .find(|x| x.key == k)
                .unwrap_or_else(|| panic!("没有 {k}"))
        };
        assert_eq!(
            by("verdict").display,
            Some(serde_json::json!({"display": "status", "tones": "passed=ok,failed=danger"}))
        );
        assert_eq!(
            by("homepage").display,
            Some(serde_json::json!({"display": "link"}))
        );
        assert_eq!(by("nickname").display, None);
        assert_eq!(by("cleared").display, Some(serde_json::json!({})));
    }

    #[test]
    fn a_display_annotation_that_is_not_valid_is_reported_and_not_kept() {
        let ttl = r#"
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix utopia: <urn:utopia:ns:> .
@prefix ex: <http://example.org/> .

ex:Run a owl:Class ; utopia:display "title" .
ex:runner a owl:ObjectProperty ; utopia:display "link" .
ex:badge a owl:DatatypeProperty ; utopia:display "badge" .
ex:homepage a owl:DatatypeProperty ; utopia:display "link" ; utopia:tones "up=ok" .
ex:orphan a owl:DatatypeProperty ; utopia:tones "up=ok" .
ex:verdict a owl:DatatypeProperty ; utopia:display "status" ; utopia:tones "passed=ok,failed" .
ex:grade a owl:DatatypeProperty ; utopia:display "status" ; utopia:tones "passed=blue" .
ex:outcome a owl:DatatypeProperty ; utopia:display "status" ; utopia:tones "passed=ok,passed=danger,failed=warn" .
"#;
        let p = project(ttl.as_bytes(), RdfFormat::Turtle).expect("解析");
        let by = |k: &str| {
            p.properties
                .iter()
                .find(|x| x.key == k)
                .unwrap_or_else(|| panic!("没有 {k}"))
        };
        assert_eq!(by("runner").display, None);
        assert_eq!(by("badge").display, None);
        assert_eq!(
            by("homepage").display,
            Some(serde_json::json!({"display": "link"}))
        );
        assert_eq!(by("orphan").display, None);
        assert_eq!(
            by("verdict").display,
            Some(serde_json::json!({"display": "status"}))
        );
        assert_eq!(
            by("grade").display,
            Some(serde_json::json!({"display": "status"}))
        );
        assert_eq!(
            by("outcome").display,
            Some(serde_json::json!({"display": "status", "tones": "passed=ok,failed=warn"}))
        );
        assert_eq!(p.unprojected.get("urn:utopia:ns:display"), Some(&3));
        assert_eq!(p.unprojected.get("urn:utopia:ns:tones"), Some(&4));
    }
}

#[cfg(test)]
mod shape_tests {
    use super::*;

    /// SHACL 形状给的 domain / range（#923），每种写法一处：
    /// - `Account`：UCO 的写法，类自己就是形状，显式 `sh:targetClass` 指向自己，属性形状
    ///   是空节点，一个带 `sh:class`、一个带 `sh:datatype`；
    /// - `Identity`：只是类加 `sh:NodeShape`，没写 `sh:targetClass`（隐式类目标）；
    /// - `DeviceShape`：有名字的节点形状，引用有名字的属性形状；
    /// - `Tool`：`owner` 在第二个类上又约束一次，值是另一个类；`version` 自己声明了
    ///   domain 与 range；逆向路径、`sh:or` 不读；`undeclared` 文件里没声明成属性；
    /// - `Usage`：`sh:targetSubjectsOf` 不是一个类。
    const SHAPES: &str = r#"
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <https://ex.example/> .

ex:Account a owl:Class, sh:NodeShape ;
    sh:property [ sh:path ex:owner ; sh:class ex:Identity ; sh:maxCount 1 ] ,
                [ sh:path ex:accountType ; sh:datatype xsd:string ] ;
    sh:targetClass ex:Account .
ex:Identity a owl:Class, sh:NodeShape ;
    sh:property [ sh:path ex:givenName ; sh:datatype xsd:string ] .
ex:Device a owl:Class .
ex:DeviceShape a sh:NodeShape ;
    sh:targetClass ex:Device ;
    sh:property ex:serialShape .
ex:serialShape sh:path ex:serial ; sh:datatype xsd:string .
ex:Organization a owl:Class .
ex:Tool a owl:Class, sh:NodeShape ;
    sh:targetClass ex:Tool ;
    sh:property [ sh:path ex:owner ; sh:class ex:Organization ] ,
                [ sh:path ex:version ; sh:datatype xsd:string ] ,
                [ sh:path [ sh:inversePath ex:uses ] ; sh:class ex:Identity ] ,
                [ sh:path ex:vendor ; sh:or ( [ sh:class ex:Identity ] [ sh:class ex:Organization ] ) ] ,
                [ sh:path ex:undeclared ; sh:datatype xsd:string ] .
ex:Usage a sh:NodeShape ;
    sh:targetSubjectsOf ex:uses ;
    sh:property [ sh:path ex:uses ; sh:class ex:Tool ] .

ex:owner a owl:ObjectProperty .
ex:uses a owl:ObjectProperty .
ex:vendor a owl:ObjectProperty .
ex:accountType a owl:DatatypeProperty .
ex:givenName a owl:DatatypeProperty .
ex:serial a owl:DatatypeProperty .
ex:version a owl:DatatypeProperty ; rdfs:domain ex:Device ; rdfs:range xsd:integer .
"#;

    fn by_iri<'a>(p: &'a OwlProjection, local: &str) -> &'a OwlProperty {
        let iri = format!("https://ex.example/{local}");
        p.properties
            .iter()
            .find(|x| x.iri == iri)
            .unwrap_or_else(|| panic!("{iri}"))
    }

    fn ex(locals: &[&str]) -> Vec<String> {
        locals
            .iter()
            .map(|l| format!("https://ex.example/{l}"))
            .collect()
    }

    #[test]
    fn a_shape_gives_a_property_its_domain_and_range() {
        let p = project(SHAPES.as_bytes(), RdfFormat::Turtle).unwrap();
        // 类自己就是形状、显式 targetClass：一个对象属性、一个数据属性
        let t = by_iri(&p, "accountType");
        assert_eq!(
            (t.domains.clone(), t.ranges.clone()),
            (ex(&["Account"]), vec![format!("{XSD}string")])
        );
        assert!(!t.ranges_union);
        // 隐式类目标：类加 sh:NodeShape，没写 targetClass
        assert_eq!(by_iri(&p, "givenName").domains, ex(&["Identity"]));
        // 有名字的节点形状引用有名字的属性形状
        let s = by_iri(&p, "serial");
        assert_eq!(
            (s.domains.clone(), s.ranges.clone()),
            (ex(&["Device"]), vec![format!("{XSD}string")])
        );
        // 约束在两个类上：domain 两个都要，range 是「哪个都行」
        let o = by_iri(&p, "owner");
        assert_eq!(o.domains, ex(&["Account", "Tool"]));
        assert_eq!(o.ranges, ex(&["Identity", "Organization"]));
        assert!(
            o.ranges_union,
            "different classes on different shapes are alternatives"
        );
    }

    #[test]
    fn a_declared_domain_and_range_win_over_a_shape() {
        let p = project(SHAPES.as_bytes(), RdfFormat::Turtle).unwrap();
        let v = by_iri(&p, "version");
        assert_eq!(v.domains, ex(&["Device"]), "not the shape's Tool");
        assert_eq!(
            v.ranges,
            vec![format!("{XSD}integer")],
            "not the shape's string"
        );
    }

    #[test]
    fn a_shape_reads_no_other_target_path_or_alternative() {
        let p = project(SHAPES.as_bytes(), RdfFormat::Turtle).unwrap();
        // 逆向路径说的不是 uses 自己的 domain；targetSubjectsOf 不是一个类
        let u = by_iri(&p, "uses");
        assert!(u.domains.is_empty() && u.ranges.is_empty(), "{u:?}");
        // sh:or 里的备选类型不读，路径本身照读
        let v = by_iri(&p, "vendor");
        assert_eq!(v.domains, ex(&["Tool"]));
        assert!(v.ranges.is_empty(), "{v:?}");
        // 形状点到的属性要文件里声明过，才建出来
        assert!(!p.properties.iter().any(|x| x.iri.ends_with("undeclared")));
    }

    #[test]
    fn shape_predicates_are_consumed_not_reported_as_unprojected() {
        let p = project(SHAPES.as_bytes(), RdfFormat::Turtle).unwrap();
        for consumed in ["targetClass", "property", "path", "class", "datatype"] {
            assert!(
                !p.unprojected
                    .keys()
                    .any(|k| k == &format!("{SH}{consumed}")),
                "sh:{consumed} is read: {:?}",
                p.unprojected
            );
        }
        // 不读的照旧报告
        assert!(
            p.unprojected.contains_key(&format!("{SH}targetSubjectsOf")),
            "{:?}",
            p.unprojected
        );
        // 三元组数照旧只数主语是 IRI 的：为属性形状留下的空节点三元组不算
        let iri_subjects = oxttl::TurtleParser::new()
            .for_reader(SHAPES.as_bytes())
            .map(Result::unwrap)
            .filter(|t| matches!(t.subject, oxrdf::NamedOrBlankNode::NamedNode(_)))
            .count();
        assert_eq!(p.triples, iri_subjects);
    }
}
