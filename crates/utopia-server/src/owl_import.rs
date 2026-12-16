//! OWL 导入：原文保真 → 投影 → 预览 → 落库。
//!
//! **预览与落库走同一个计划**。两条独立的代码路径迟早分叉，而分叉的后果是
//! 用户点确认之后发生的事与他刚看过的不一样——那比没有预览更糟。
//!
//! 匹配按 **IRI** 不按 key：上游改一次 `rdfs:label`，派生出的 key 就变了，
//! 按 key 匹配会把同一个类当新类建出来，实体全留在孤儿上（见 0001 P2）。

use std::collections::{BTreeMap, HashMap, HashSet};

use utopia_core::AppResult;
use utopia_ingest::ontology_rdf::{self, OwlProjection, RdfFormat};
use uuid::Uuid;

use crate::state::AppState;

/// 一个类/属性在这次导入里的去向。
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// 本体里没有这个 IRI → 新建
    Create,
    /// IRI 已在 → 更新标签与描述（key 不动：它可能已被引用）
    Update,
    /// key 被另一个 IRI 占着 → 跳过并报告，不悄悄改名也不覆盖
    KeyTaken,
    /// key 被另一个 IRI 占着，但对齐表说那两个是**同一个东西** → 跳过且不算冲突。
    /// 与 KeyTaken 分开，是因为它不需要人裁：少建一个重复的类正是想要的结果
    Aligned,
    /// 词表自己说这条属性已被另一条取代（`schema:supersededBy`），而取代它的那条
    /// 在这个文件里或库里 → 不建。建了就是两个 key 指同一个关系：抽取的精确 key
    /// 命中让 `employees` 与 `employee` 永久分家，屈折归一根本没机会开口（#560）。
    /// 不建之后，模型说 `employees` 会折到 `employee` 上
    Superseded,
}

/// 一个属性在这次导入里会不会被建出来，以及为什么。
///
/// **预览必须说得出为什么**。上一版只报了"解析到 54 个属性"，读者无从判断
/// 那是"都会建"还是"一个都不建"——而实际上是后者。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "outcome", content = "detail")]
pub enum AttrNote {
    /// 会建，用这个 datatype
    Datatype(&'static str),
    /// 会建成 text：没写 range，词汇表没做声明，text 是诚实的超集
    NoRange,
    /// 会建成 text：range 是可读字面量但我们表达不了它的类型（`xsd:time` 等）。
    /// 报出原 IRI，人可以改成更合适的类型；但值先落下来，不能因为类型糙就丢知识
    DegradedToText(String),
    /// 不建：抽取器不可能从散文里读出这种值（二进制、XML 片段、XML 内部标识）。
    /// 建了也永远填不上，只会给每个文本块的提示词多一行死噪音
    UnusableRange(String),
    /// 不建：没写 domain。属性必须挂在一个类上，这是 store 层的硬约束
    NoDomain,

    /// 不建：domain 指向的类**在这个文件里，但被跳过了**（多半是 key 撞车）。
    /// 与 UnknownDomain 分开报，因为处置不同：这个能通过给现有的类改名解开
    DomainSkipped(String),
    /// 不建：domain 指向一个这个文件里压根没有的类（外部词汇表）
    UnknownDomain(String),
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PlannedItem {
    pub iri: String,
    pub key: String,
    pub label: String,
    pub has_description: bool,
    pub disposition: Disposition,
    /// 关系专用：导入声明它是函数性的 —— 预览必须把这些单独列出来
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub functional: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict_with: Option<String>,
    /// 属性专用：会以什么 datatype 建，或为什么建不了
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attr: Option<AttrNote>,
}

/// 一次导入的完整计划。预览返回它，落库也执行它。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ImportPlan {
    pub format: String,
    pub triples: usize,
    pub classes: Vec<PlannedItem>,
    pub relations: Vec<PlannedItem>,
    pub attributes: Vec<PlannedItem>,
    /// 出现过但今天不消费的公理 → 次数。**不是"已跳过"，是"暂未投影"**
    pub unprojected: Vec<(String, usize)>,
    /// 没有 `rdfs:comment` 的类数。它们在抽取里质量会明显偏低——
    /// description 逐字进提示词，是模型判断"什么算这个类"的唯一依据
    pub classes_without_description: usize,
    /// 声明为函数性的关系数。**这是 part_of 那个坑的企业版**：本体声明唯一，
    /// 数据不遵守，导完就是一队假冲突
    pub functional_relations: usize,
}

/// 属性的去向。**domain 先判**：没有 domain 的属性根本建不出来，
/// 这时它的 range 是什么已经不重要了。
fn attr_note(
    p: &ontology_rdf::OwlProperty,
    vocab: &ontology_rdf::VocabDatatypes,
    resolvable: &HashSet<&str>,
    in_file: &HashSet<&str>,
) -> AttrNote {
    if p.domains.is_empty() {
        return AttrNote::NoDomain;
    }
    // **一个都解析不出来才算失败**：多个 domain 里有一部分被跳过时，
    // 属性仍然建，只是少挂几个类——比整条丢掉强，而被跳过的那些类
    // 在计划里各自报告过 key 撞车
    if !p.domains.iter().any(|d| resolvable.contains(d.as_str())) {
        let first = &p.domains[0];
        return if in_file.contains(first.as_str()) {
            AttrNote::DomainSkipped(first.clone())
        } else {
            AttrNote::UnknownDomain(first.clone())
        };
    }
    match ontology_rdf::map_range_of(p, vocab) {
        ontology_rdf::RangeMapping::Datatype(dt) => AttrNote::Datatype(dt),
        ontology_rdf::RangeMapping::Absent => AttrNote::NoRange,
        ontology_rdf::RangeMapping::Degraded(iri) => AttrNote::DegradedToText(iri),
        ontology_rdf::RangeMapping::Unusable(iri) => AttrNote::UnusableRange(iri),
    }
}

/// 属性会不会被建出来，以及用什么 datatype。落库与统计共用它，
/// 免得"预览说会建"和"实际建了"两处各判一次而分叉。
fn attr_datatype(note: &AttrNote) -> Option<&'static str> {
    match note {
        AttrNote::Datatype(dt) => Some(dt),
        // 没写 range，或写了但类型表达不了：值仍是字面量，
        // text 是拦不住任何东西的诚实超集
        AttrNote::NoRange | AttrNote::DegradedToText(_) => Some("text"),
        _ => None,
    }
}

/// 一条**对象关系**落库时的那一组 OWL 公理。
///
/// 与 [`attribute_axioms`] 分开：两者写的不是同一份声明，分开写就不会分叉。
/// 新建与重导入两条路共用它——两条路各写一次就迟早分叉，而分叉的后果是
/// 「文件里说了单值，库里那条不是」
///
/// **三态**：文件没声明的公理是「没说」，不是「说了不是」（见
/// [`utopia_store::ontology::Axioms`]）。新建那一路没有「原样」可留，
/// 于是没说的落成 `false`
fn axioms_of(p: &ontology_rdf::OwlProperty) -> utopia_store::ontology::Axioms {
    utopia_store::ontology::Axioms {
        functional: declared(p.functional),
        inverse_functional: declared(p.inverse_functional),
        transitive: declared(p.transitive),
        symmetric: declared(p.symmetric),
        asymmetric: declared(p.asymmetric),
        irreflexive: declared(p.irreflexive),
    }
}

/// 一条**数据属性**落库时的那一组 OWL 公理。
///
/// **只有函数性有意义**：其余那几条说的都是**实体之间**的边，而属性的宾语是
/// 字面值。`owl:InverseFunctionalProperty` 落在数据属性上没有意义——字面值
/// 不会被「占用」
///
/// **三态**：文件没声明 `owl:FunctionalProperty` 是「没说」，不是「说了不是」
/// （见 [`utopia_store::ontology::Axioms`]）。新建那一路没有「原样」可留，
/// 于是没说的落成 `false`。
fn attribute_axioms(p: &ontology_rdf::OwlProperty) -> utopia_store::ontology::Axioms {
    utopia_store::ontology::Axioms {
        functional: declared(p.functional),
        inverse_functional: None,
        transitive: None,
        symmetric: None,
        asymmetric: None,
        irreflexive: None,
    }
}

/// 文件声明了的公理 → `Some(true)`；没说的 → `None`（**不是** `Some(false)`）
///
/// OWL 没有否定式：文件没写 `owl:FunctionalProperty` 说的不是「它不是函数性」，
/// 只是没说。重导入时把没说的抹成 false，是把沉默当成了否决
fn declared(on: bool) -> Option<bool> {
    on.then_some(true)
}

/// 这次导入会不会改掉已有属性的公理？
///
/// 只看**文件明确声明了**的那几位：文件没说的不是「说了不是」，重导入时留在原样，
/// 那就没有什么可改的，判据也就没变
async fn axioms_would_change(
    pool: &sqlx::PgPool,
    kb_id: Uuid,
    plan: &ImportPlan,
    by_prop_iri: &HashMap<&str, &ontology_rdf::OwlProperty>,
) -> AppResult<bool> {
    let updating: Vec<&str> = plan
        .relations
        .iter()
        .chain(plan.attributes.iter())
        .filter(|i| i.disposition == Disposition::Update)
        .map(|i| i.iri.as_str())
        .collect();
    if updating.is_empty() {
        return Ok(false);
    }
    let existing: Vec<(String, bool, bool, bool, bool, bool, bool)> = sqlx::query_as(
        "SELECT iri, functional, inverse_functional, is_transitive,
                is_symmetric, is_asymmetric, is_irreflexive
           FROM relation_types
          WHERE kb_id = $1 AND iri = ANY($2) AND iri IS NOT NULL",
    )
    .bind(kb_id)
    .bind(&updating)
    .fetch_all(pool)
    .await?;
    let by_iri: HashMap<&str, utopia_core::models::RelationAxioms> = existing
        .iter()
        .map(|(iri, f, inv, t, s, a, ir)| {
            (
                iri.as_str(),
                utopia_core::models::RelationAxioms {
                    functional: *f,
                    inverse_functional: *inv,
                    transitive: *t,
                    symmetric: *s,
                    asymmetric: *a,
                    irreflexive: *ir,
                    inverse_of: None,
                    sub_property_of: None,
                },
            )
        })
        .collect();
    Ok(plan
        .relations
        .iter()
        .chain(plan.attributes.iter())
        .filter(|i| i.disposition == Disposition::Update)
        .any(|i| {
            let (Some(old), Some(p)) =
                (by_iri.get(i.iri.as_str()), by_prop_iri.get(i.iri.as_str()))
            else {
                return false;
            };
            let declared = if p.is_datatype {
                attribute_axioms(p)
            } else {
                axioms_of(p)
            };
            declared.differs_from(old)
        }))
}

impl ImportPlan {
    /// 建不出来的属性，按原因分组计数。**预览里报总数是不够的**——
    /// "54 个属性"读不出那是都会建还是一个都不建，而实际上取决于原因。
    pub fn attr_skips(&self) -> BTreeMap<&str, usize> {
        let mut out: BTreeMap<&str, usize> = BTreeMap::new();
        for a in &self.attributes {
            if a.disposition == Disposition::KeyTaken {
                *out.entry("key_taken").or_default() += 1;
                continue;
            }
            if a.disposition == Disposition::Superseded {
                *out.entry("superseded").or_default() += 1;
                continue;
            }
            let reason = match a.attr.as_ref() {
                Some(AttrNote::Datatype(_))
                | Some(AttrNote::NoRange)
                | Some(AttrNote::DegradedToText(_)) => continue,
                Some(AttrNote::UnusableRange(_)) => "unusable_range",
                Some(AttrNote::NoDomain) => "no_domain",
                Some(AttrNote::DomainSkipped(_)) => "domain_skipped",
                Some(AttrNote::UnknownDomain(_)) => "unknown_domain",
                None => continue,
            };
            *out.entry(reason).or_default() += 1;
        }
        out
    }
}

/// 解析文件并对着现有本体算出计划。不写任何东西。
pub async fn plan(
    state: &AppState,
    kb_id: Uuid,
    filename: &str,
    bytes: &[u8],
) -> AppResult<(ImportPlan, OwlProjection, RdfFormat)> {
    let format = RdfFormat::detect(filename, bytes);
    let proj = ontology_rdf::project(bytes, format).map_err(|e| {
        utopia_core::AppError::invalid_detail(
            "bad_ontology_file",
            "Could not parse this ontology file",
            e.to_string(),
        )
    })?;

    // 现有本体：按 IRI 与按 key 各建一份索引，两种冲突分别判
    let etypes = utopia_store::graph::entity_types(&state.pool, kb_id).await?;
    let rtypes = utopia_store::graph::relation_types(&state.pool, kb_id).await?;
    let e_by_iri: HashMap<&str, &_> = etypes
        .iter()
        .filter_map(|t| t.iri.as_deref().map(|i| (i, t)))
        .collect();
    let e_by_key: HashMap<&str, &_> = etypes.iter().map(|t| (t.key.as_str(), t)).collect();
    let r_by_iri: HashMap<&str, &_> = rtypes
        .iter()
        .filter_map(|t| t.iri.as_deref().map(|i| (i, t)))
        .collect();
    let r_by_key: HashMap<&str, &_> = rtypes.iter().map(|t| (t.key.as_str(), t)).collect();

    // 这次结束后能解析出 id 的类 IRI：文件里新建或更新的，加上库里已有同 IRI 的。
    // key 撞车被跳过的**不在其列**——它不会被建出来，挂在它上面的属性也就无处可挂
    // 本次导入内部也会撞 key：不同 IRI 派生出同一个短标签
    //（FOAF 的 familyName 与 family_name 都成了 family_name）。
    // 只对着库里查是不够的——那样第二个在预览里显示"会新建"，
    // 落库时被 ON CONFLICT 悄悄丢掉，预览就说了假话
    //
    // **两个命名空间，不是一个**：类进 entity_types、关系与属性进 relation_types，
    // 各有各的 (kb_id, key) 唯一约束。合成一张表就是凭空多出一条约束——
    // 而且代价具体：schema.org 的 location / address 是属性，却先被
    // OMG Commons 的 Location / Address 两个**类**占了名字（类先处理），
    // 于是抽取时模型点名要 location，库里偏偏没有
    let mut claimed_class: HashMap<&str, &str> = HashMap::new();
    let mut claimed_prop: HashMap<&str, &str> = HashMap::new();

    let mut classes = Vec::new();
    for c in &proj.classes {
        // 对齐表判为"同名不同义"时，用它声明的 key 顶替派生出来的那个
        let mut renamed_key: Option<&'static str> = None;
        let (disposition, conflict_with) = if let Some(prev) = claimed_class.get(c.key.as_str()) {
            (Disposition::KeyTaken, Some((*prev).to_string()))
        } else if e_by_iri.contains_key(c.iri.as_str()) {
            (Disposition::Update, None)
        } else if let Some(existing) = e_by_key.get(c.key.as_str()) {
            match existing.iri.as_deref() {
                // **占位者没有 IRI：认领它。**
                //
                // 没有 IRI 意味着这个类是本地起的名字（种子本体、或者手工建的），
                // 不是另一个词汇表的同名词。导入说的是"这个 IRI 就是那个类"，
                // 而这一步不做，整棵树就是断的：schema.org 的 Organization
                // 撞上内置的 organization 被跳过，于是 Corporation 的父类指向
                // 一个没建出来的东西——内置那几个基类一个子类都挂不上，
                // 类型精化无从谈起。
                None => (Disposition::Update, None),
                // 已经有一个**不同的** IRI：两个词汇表争同一个短标签。
                // 先查预制包的对齐表——那是**声明**的处置，重导入结果一样，
                // 所以下面那条"不自动加后缀"的理由对它不适用
                Some(other) => match crate::pack_alignment::lookup(&c.iri, other) {
                    // 同义：已有的那个就是它，少建一个重复的类正是想要的
                    Some(crate::pack_alignment::Alignment::SameAs) => {
                        (Disposition::Aligned, existing.iri.clone())
                    }
                    // 同名不同义：换一个声明好的 key 建出来
                    Some(crate::pack_alignment::Alignment::Rename(k)) => {
                        renamed_key = Some(k);
                        (Disposition::Create, None)
                    }
                    // 表里没有：这是真冲突。不自动加后缀——那会让重导入
                    // 认不出自己上次建的是哪个
                    None => (Disposition::KeyTaken, existing.iri.clone()),
                },
            }
        } else {
            (Disposition::Create, None)
        };
        // 改名与原名都是借用（前者 'static，后者借自 proj），统一成一个引用用完再落地
        let key: &str = renamed_key.unwrap_or(c.key.as_str());
        if !matches!(disposition, Disposition::KeyTaken | Disposition::Aligned) {
            claimed_class.insert(key, c.iri.as_str());
        }
        classes.push(PlannedItem {
            iri: c.iri.clone(),
            key: key.to_string(),
            label: c.label.clone(),
            has_description: !c.description.trim().is_empty(),
            disposition,
            functional: false,
            conflict_with,
            attr: None,
        });
    }

    // 文件里出现过的类（含被跳过的）——用来区分它被跳过了与它压根不在这个文件里
    let in_file: HashSet<&str> = proj.classes.iter().map(|c| c.iri.as_str()).collect();
    let resolvable: HashSet<&str> = classes
        .iter()
        .filter(|c| c.disposition != Disposition::KeyTaken)
        .map(|c| c.iri.as_str())
        .chain(e_by_iri.keys().copied())
        .collect();

    let mut relations = Vec::new();
    let mut attributes = Vec::new();
    // 让位的属性只在取代它的那条**能落地**时才跳过：取代者在这个文件里，或库里已有。
    // 取代者不在场时照建——否则一份只带了让位方的小词表会一条都建不出来
    let prop_iris: HashSet<&str> = proj.properties.iter().map(|p| p.iri.as_str()).collect();
    for p in &proj.properties {
        let successor = p
            .superseded_by
            .as_deref()
            .filter(|s| prop_iris.contains(s) || r_by_iri.contains_key(s));
        let (disposition, conflict_with) = if let Some(s) = successor {
            (Disposition::Superseded, Some(s.to_string()))
        } else if let Some(prev) = claimed_prop.get(p.key.as_str()) {
            (Disposition::KeyTaken, Some((*prev).to_string()))
        } else if r_by_iri.contains_key(p.iri.as_str()) {
            (Disposition::Update, None)
        } else if let Some(existing) = r_by_key.get(p.key.as_str()) {
            (Disposition::KeyTaken, existing.iri.clone())
        } else {
            (Disposition::Create, None)
        };
        if !matches!(disposition, Disposition::KeyTaken | Disposition::Superseded) {
            claimed_prop.insert(p.key.as_str(), p.iri.as_str());
        }
        let mut item = PlannedItem {
            iri: p.iri.clone(),
            key: p.key.clone(),
            label: p.label.clone(),
            has_description: !p.description.trim().is_empty(),
            disposition,
            functional: p.functional,
            conflict_with,
            attr: None,
        };
        if p.is_datatype {
            item.attr = Some(attr_note(p, &proj.vocab_datatypes, &resolvable, &in_file));
            attributes.push(item);
        } else {
            relations.push(item);
        }
    }

    let mut unprojected: Vec<(String, usize)> = proj
        .unprojected
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    unprojected.sort_by_key(|(_, n)| std::cmp::Reverse(*n));

    let plan = ImportPlan {
        format: format!("{format:?}").to_lowercase(),
        triples: proj.triples,
        classes_without_description: classes.iter().filter(|c| !c.has_description).count(),
        // 单值属性也会闭合上一个值，一起数进这条警告（#1593）
        functional_relations: relations
            .iter()
            .chain(attributes.iter())
            .filter(|r| r.functional)
            .count(),
        classes,
        relations,
        attributes,
        unprojected,
    };
    Ok((plan, proj, format))
}

/// 装完一组包之后再过一遍：把 domain / range 指向**别的包里的类**的那些关系接上。
///
/// 单次导入认本文件里的类和库里已有的类（见 [`apply`] 里的 resolve），但包是挨个
/// 装的：装 W3C Org 时 FOAF 还没来，`headOf` 的 `rdfs:domain foaf:Agent` 就落了空；
/// 等 FOAF 装好，没人回头补。没有 domain 的谓词判不出方向，
/// 反向的 `Project Aurora head_of Li Ting` 就原样进图（#222）。
///
/// 只补不删，关联表 ON CONFLICT DO NOTHING，重复跑无害。属性不在这里：属性的
/// 去向在计划阶段就定了（没有 domain 的根本建不出来），事后补 domain 改不了它
/// 已经是不是一列的事实
pub async fn relink_domains_ranges(
    state: &AppState,
    kb_id: Uuid,
    filename: &str,
    bytes: &[u8],
) -> AppResult<(usize, usize)> {
    let format = RdfFormat::detect(filename, bytes);
    let proj = ontology_rdf::project(bytes, format).map_err(|e| {
        utopia_core::AppError::invalid_detail(
            "bad_ontology_file",
            "Could not parse this ontology file",
            e.to_string(),
        )
    })?;
    let classes: HashMap<String, Uuid> = utopia_store::graph::entity_types(&state.pool, kb_id)
        .await?
        .into_iter()
        .filter_map(|t| t.iri.clone().map(|i| (i, t.id)))
        .collect();
    let relations: HashMap<String, Uuid> = utopia_store::graph::relation_types(&state.pool, kb_id)
        .await?
        .into_iter()
        .filter_map(|r| r.iri.clone().map(|i| (i, r.id)))
        .collect();
    let mut link_d: Vec<(Uuid, Uuid)> = Vec::new();
    let mut link_r: Vec<(Uuid, Uuid)> = Vec::new();
    for p in &proj.properties {
        if p.is_datatype {
            continue;
        }
        let Some(&rid) = relations.get(&p.iri) else {
            continue;
        };
        link_d.extend(
            p.domains
                .iter()
                .filter_map(|d| classes.get(d).map(|&t| (rid, t))),
        );
        link_r.extend(
            p.ranges
                .iter()
                .filter_map(|r| classes.get(r).map(|&t| (rid, t))),
        );
    }
    utopia_store::ontology::link_domains_ranges_bulk(&state.pool, &link_d, &link_r).await?;
    Ok((link_d.len(), link_r.len()))
}

/// 执行计划。属性在类之后落库——它们要挂在 domain 上，而 domain 要等
/// 类先建好并解析 IRI → id（就是下面那个 `id_of`）。
///
/// `via_token`：代 `actor` 导入的那枚令牌，只进审计行（0014 决定 6）；会话是 None
pub async fn apply(
    state: &AppState,
    kb_id: Uuid,
    actor: Uuid,
    via_token: Option<Uuid>,
    filename: &str,
    bytes: &[u8],
) -> AppResult<(Uuid, ImportPlan)> {
    let (plan, proj, format) = plan(state, kb_id, filename, bytes).await?;

    // 第一层：原文按内容寻址进 blob。**先存原文再改本体**——投影失败可以重来，
    // 原文丢了就永远回不去
    let sha = sha256_hex(bytes);
    state
        .blob
        .put(&sha, bytes)
        .await
        .map_err(utopia_core::AppError::Other)?;

    let by_iri: HashMap<&str, &_> = proj.classes.iter().map(|c| (c.iri.as_str(), c)).collect();
    // 已在库里的类：IRI → id。Aligned 要靠它把"同义的那个"接上父类引用
    let existing_by_iri: HashMap<String, Uuid> =
        utopia_store::graph::entity_types(&state.pool, kb_id)
            .await?
            .into_iter()
            .filter_map(|t| t.iri.clone().map(|i| (i, t.id)))
            .collect();
    let mut created_classes = 0usize;
    let mut updated_classes = 0usize;
    // IRI → 本体里的 id，父类解析要用
    let mut id_of: HashMap<String, Uuid> = HashMap::new();

    // **新建的类一次插完，不逐条来。**
    //
    // 逐条 `execute(pool)` 每条各自提交，schema.org 那种量级（968 个类加约
    // 1500 个属性）是五千次 fsync——实测导入 45 秒。同样的行数放进一条
    // UNNEST 语句是 536 毫秒。Update 与 Aligned 留在下面逐条走：它们在
    // 空库上是个位数，而且各自要读一次现状，批不起来。
    let new_classes: Vec<(String, String, String, String)> = plan
        .classes
        .iter()
        .filter(|i| i.disposition == Disposition::Create)
        .filter_map(|i| by_iri.get(i.iri.as_str()).map(|c| (i, *c)))
        // key 用 item 的：对齐表判为同名不同义时它是改过的那个
        .map(|(i, c)| {
            (
                i.key.clone(),
                c.label.clone(),
                c.description.clone(),
                c.iri.clone(),
            )
        })
        .collect();
    let created_ids =
        utopia_store::ontology::create_entity_types_bulk(&state.pool, kb_id, &new_classes).await?;
    for (key, label, _, iri) in &new_classes {
        let _ = label;
        if let Some(id) = created_ids.get(key) {
            id_of.insert(iri.clone(), *id);
            created_classes += 1;
        }
    }

    for item in &plan.classes {
        let Some(c) = by_iri.get(item.iri.as_str()) else {
            continue;
        };
        match item.disposition {
            // 上面已经批量建好了
            Disposition::Create => {}
            Disposition::Update => {
                // 两种 Update：这个 IRI 上次导过（按 IRI 找得到），
                // 或者它要认领一个同名的本地类（按 key 找，且那一行还没有 IRI）
                let updated = utopia_store::ontology::update_type_from_import(
                    &state.pool,
                    kb_id,
                    &c.iri,
                    &c.label,
                    &c.description,
                )
                .await?;
                let id = match updated {
                    Some(id) => Some(id),
                    None => {
                        utopia_store::ontology::adopt_iri_onto_key(
                            &state.pool,
                            kb_id,
                            &c.key,
                            &c.iri,
                        )
                        .await?
                    }
                };
                if let Some(id) = id {
                    id_of.insert(c.iri.clone(), id);
                    updated_classes += 1;
                }
            }
            // key 被占：报告过了，不动
            // 同义：不建。但要把 IRI 指向已有那个类的 id，否则以它为父类的
            // 子类会解析不到，整棵树在这里断掉
            Disposition::Aligned => {
                if let Some(target) = item.conflict_with.as_deref() {
                    if let Some(id) = existing_by_iri.get(target) {
                        id_of.insert(c.iri.clone(), *id);
                    }
                }
            }
            // 类没有让位一说（schema:supersededBy 只标属性），穷举是为了编译器替我们看着
            Disposition::KeyTaken | Disposition::Superseded => {}
        }
    }

    // 父类第二遍解析：第一遍时父类可能还没建出来
    // (子, 父) 边先攒着，一次插完
    let mut parent_edges: Vec<(Uuid, Uuid)> = Vec::new();
    for c in &proj.classes {
        let Some(&child) = id_of.get(&c.iri) else {
            continue;
        };
        // **全部父类**，不再只取第一个。FOAF 的 Person 同时是 Agent 与
        // SpatialThing，丢掉后一支就让 domain 在那支上的属性判定不过。
        // 指向没被建出来的类的那些父自然落选——少一支比整条不挂强
        let parents: Vec<Uuid> = c
            .parents
            .iter()
            .filter_map(|iri| id_of.get(iri).copied())
            .collect();
        parent_edges.extend(parents.into_iter().map(|p| (child, p)));
    }
    // 一次插完。单条版每次都跑一个递归 CTE 查环，schema.org 有 975 条父类边，
    // 就是 975 次递归查询加 975 次提交。
    //
    // **批量版不查环。** 单条版对成环的处置本来也只是跳过那一条（`let _ =`），
    // 不中断导入；而导入完之后本体页仍然能发现并让人处理。用九百多次递归查询
    // 换一个"发现得早一点"，不划算
    utopia_store::ontology::set_parents_bulk(&state.pool, &parent_edges).await?;

    // 类互斥同理攒一批（见 `relation_types` 的公理列）。指向没被建出来的类的那些自然落选——
    // 一条互斥声明的两端都得在这个库里,才谈得上拿它判矛盾
    let mut disjoint_edges: Vec<(Uuid, Uuid)> = Vec::new();
    for c in &proj.classes {
        let Some(&a) = id_of.get(&c.iri) else {
            continue;
        };
        for other in &c.disjoint_with {
            if let Some(&b) = id_of.get(other) {
                disjoint_edges.push((a, b));
            }
        }
    }
    utopia_store::ontology::set_disjoint_bulk(&state.pool, kb_id, &disjoint_edges).await?;

    let by_prop_iri: HashMap<&str, &_> = proj
        .properties
        .iter()
        .map(|p| (p.iri.as_str(), p))
        .collect();
    // 这次导入会不会改掉已有属性的公理？**改了就要重检一遍违规**（0062）：
    // 公理是判据的一半，判据变了检出结果就变了——一条关系不再函数性，它那些冲突
    // 该收场；一条关系变成函数性，之前没检出的冲突该出来。
    //
    // **对账在这一层做一次，不逐行做**：逐行重检意味着整次导入跑 N 次全图求解，
    // 那条路走不通。基线在写入之前取，对账在写入之后做——与页面上改属性时
    // `update_relation_type` 做的同一对，只是范围是整次导入。
    let mut baseline = None;
    if axioms_would_change(&state.pool, kb_id, &plan, &by_prop_iri).await? {
        let mut t = state.pool.begin().await?;
        baseline = Some(utopia_store::reasoning::detection_keys(&mut t, kb_id).await?);
        t.commit().await?;
    }
    // 一个类 IRI 落在哪个类上。**两处都用它**：关系与属性的 domain/range 走同一条
    // 规则，少查一处就会让「预览说会建、落库时丢掉」这种事发生（#222 那次就是
    // 关系这边丢 domain，属性这边又丢了一次）
    //
    // **库里已有的类也算数。** 从前只认本文件里的类，于是 W3C Org 的
    // `headOf rdfs:domain foaf:Agent` 在 FOAF 已经装好的库里照样丢 domain，
    // 而没有 domain 的谓词根本判不出方向（#222）
    let resolve = |iris: &[String]| -> Vec<Uuid> {
        iris.iter()
            .filter_map(|i| {
                id_of
                    .get(i)
                    .copied()
                    .or_else(|| existing_by_iri.get(i).copied())
            })
            .collect()
    };
    // 关系。此前 apply 完全跳过它们——预览却在关系那行写着"N new"，
    // 承诺了不会发生的事。这与今天修掉的 key 撞车缺陷是同一种。
    //
    // **functional / inverse_functional 照词汇表的声明写下去**：它们是时态引擎
    // 自动闭合事实的依据，猜错会成批造假冲突（part_of 那次 59 条）。所以不猜——
    // 词汇表说是就是，预览已经把它们单独列出来让人过目。
    let mut created_rels = 0usize;
    let mut updated_rels = 0usize;
    let mut new_rels: Vec<utopia_store::ontology::BulkRelation> = Vec::new();
    // (key, domains, ranges)：关系 id 要等批量插完才有，先按 key 记着
    let mut pending_links: Vec<(String, Vec<Uuid>, Vec<Uuid>)> = Vec::new();
    for item in &plan.relations {
        if matches!(
            item.disposition,
            Disposition::KeyTaken | Disposition::Superseded
        ) {
            continue;
        }
        let Some(p) = by_prop_iri.get(item.iri.as_str()) else {
            continue;
        };
        // domain/range 指向没被建出来的类时只丢那一个，不丢整条关系：
        // 关系不像属性那样必须挂在类上，没有 domain 就是"不限主语类型"。
        let domains = resolve(&p.domains);
        let ranges = resolve(&p.ranges);

        if item.disposition == Disposition::Update {
            if utopia_store::ontology::update_relation_from_import(
                &state.pool,
                kb_id,
                &p.iri,
                &p.label,
                &p.description,
                &domains,
                &ranges,
                p.temporal.as_deref(),
                p.unit.as_deref(),
                axioms_of(p),
            )
            .await?
            {
                updated_rels += 1;
            }
            continue;
        }
        // 新建的攒起来一次插——理由同上面的类
        new_rels.push(utopia_store::ontology::BulkRelation {
            key: p.key.clone(),
            label: p.label.clone(),
            description: p.description.clone(),
            iri: p.iri.clone(),
            kind: "relation",
            datatype: None,
            functional: p.functional,
            inverse_functional: p.inverse_functional,
            transitive: p.transitive,
            symmetric: p.symmetric,
            asymmetric: p.asymmetric,
            irreflexive: p.irreflexive,
            // 本体用 `utopia:temporal` 说了的照它说的（0031）；没说的是 state
            temporal: p.temporal.as_deref().unwrap_or("state").to_string(),
            display: serde_json::json!({}),
            unit: p.unit.clone(),
        });
        pending_links.push((p.key.clone(), domains, ranges));
    }
    let rel_ids =
        utopia_store::ontology::create_relation_types_bulk(&state.pool, kb_id, &new_rels).await?;
    created_rels += rel_ids.len();

    // 逆与父属性指的是**另一个关系类型**，id 要等全部插完才有——所以是第二遍。
    // 一遍过只能处理「父属性恰好排在前面」的文件，而 RDF 三元组没有顺序。
    //
    // 新建的与已存在的都收：一份本体重导时，这两条声明可能是这次才加上的
    //
    // **只收关系，不收属性**：库里不让属性带逆与父属性（`validate_property_links`：
    // 「An attribute cannot have an inverse or a super-property」），所以属性那边
    // 本来就没有这两条声明要搬
    let mut inv_pairs: Vec<(String, String)> = Vec::new();
    let mut sub_pairs: Vec<(String, String)> = Vec::new();
    for item in &plan.relations {
        let Some(p) = by_prop_iri.get(item.iri.as_str()) else {
            continue;
        };
        if let Some(o) = &p.inverse_of {
            inv_pairs.push((p.iri.clone(), o.clone()));
        }
        if let Some(o) = &p.sub_property_of {
            sub_pairs.push((p.iri.clone(), o.clone()));
        }
    }
    let (linked_inv, linked_sub) = utopia_store::ontology::link_property_axioms_bulk(
        &state.pool,
        kb_id,
        &inv_pairs,
        &sub_pairs,
    )
    .await?;
    // 关联行也摊平：单条版对每条关系跑 4 句（两张表各一次 DELETE 一次 INSERT），
    // 一千五百条关系就是六千次提交
    let mut link_d: Vec<(Uuid, Uuid)> = Vec::new();
    let mut link_r: Vec<(Uuid, Uuid)> = Vec::new();
    for (key, domains, ranges) in &pending_links {
        let Some(rid) = rel_ids.get(key) else {
            continue;
        };
        link_d.extend(domains.iter().map(|d| (*rid, *d)));
        link_r.extend(ranges.iter().map(|r| (*rid, *r)));
    }
    utopia_store::ontology::link_domains_ranges_bulk(&state.pool, &link_d, &link_r).await?;

    // 属性：类建完、id_of 填好之后才轮到它们。计划里已经算出了每个属性的去向，
    // **这里只执行，不重新判断**——两处各判一次就会分叉，而分叉意味着
    // 预览说的和实际做的不是一回事
    let mut created_attrs = 0usize;
    let mut updated_attrs = 0usize;
    let mut new_attrs: Vec<utopia_store::ontology::BulkRelation> = Vec::new();
    let mut pending_attr_domains: Vec<(String, Vec<Uuid>)> = Vec::new();
    let mut attr_displays: Vec<(&str, &serde_json::Value)> = Vec::new();
    for item in &plan.attributes {
        if matches!(
            item.disposition,
            Disposition::KeyTaken | Disposition::Superseded
        ) {
            continue;
        }
        let (Some(note), Some(p)) = (item.attr.as_ref(), by_prop_iri.get(item.iri.as_str())) else {
            continue;
        };
        if let (Disposition::Update, Some(display)) = (&item.disposition, &p.display) {
            attr_displays.push((p.iri.as_str(), display));
        }
        let Some(dt) = attr_datatype(note) else {
            continue;
        };
        // **已按 IRI 认下的属性走更新**：它已经在库里了，批量插入那句
        // `ON CONFLICT DO NOTHING` 碰不到它——不单独更新，它就一直停在旧值上：
        // 文件里说了单值、说了收什么类型的值、说了单位，库里那条都还是旧的。
        // 而预览说的是「会更新 N」
        if item.disposition == Disposition::Update {
            if utopia_store::ontology::update_attribute_from_import(
                &state.pool,
                kb_id,
                &p.iri,
                &p.label,
                &p.description,
                dt,
                p.unit.as_deref(),
                attribute_axioms(p),
            )
            .await?
            {
                updated_attrs += 1;
            }
            continue;
        }
        // 计划阶段判为可解析、落库时却没有 id 的（类被跳过或更新失败）自然落选；
        // 全落选就不建，而不是造一个挂空的属性
        //
        // **和关系走同一个 `resolve`**：只查 `id_of` 的话，domain 类是「文件里
        // 没有、库里已经有」的那些（一份挂在现成本体上的小词表，全是这种）就查不
        // 到，属性被悄悄丢掉——而计划阶段是算它们可解析的，预览说的是「会建」
        let domain_ids = resolve(&p.domains);
        if domain_ids.is_empty() {
            continue;
        }
        new_attrs.push(utopia_store::ontology::BulkRelation {
            key: p.key.clone(),
            label: p.label.clone(),
            description: p.description.clone(),
            iri: p.iri.clone(),
            kind: "attribute",
            datatype: Some(dt.to_string()),
            // 单值照词汇表的声明写（#1593）：页面上属性可以设成「单值——新值会闭合上一个」，
            // 导出也写 owl:FunctionalProperty，导入从前一律写 false，往返一次就丢了。
            // 其余公理是关于**实体之间**的边，属性的宾语是字面值，仍不写
            functional: p.functional,
            inverse_functional: false,
            transitive: false,
            symmetric: false,
            asymmetric: false,
            irreflexive: false,
            // 属性建成 state，页面也不给别的选（0031 的「未决」里那一条）
            temporal: "state".to_string(),
            display: p.display.clone().unwrap_or_else(|| serde_json::json!({})),
            unit: p.unit.clone(),
        });
        pending_attr_domains.push((p.key.clone(), domain_ids));
    }
    utopia_store::ontology::set_displays_from_import(&state.pool, kb_id, &attr_displays).await?;
    let attr_ids =
        utopia_store::ontology::create_relation_types_bulk(&state.pool, kb_id, &new_attrs).await?;
    created_attrs += attr_ids.len();
    let mut attr_links: Vec<(Uuid, Uuid)> = Vec::new();
    for (key, domains) in &pending_attr_domains {
        let Some(aid) = attr_ids.get(key) else {
            continue;
        };
        attr_links.extend(domains.iter().map(|d| (*aid, *d)));
    }
    utopia_store::ontology::link_domains_ranges_bulk(&state.pool, &attr_links, &[]).await?;

    // 判据改过了就按新本体对账（0062）：基线是写入之前取的，这里是写入之后。
    // 一条关系不再函数性，它那些冲突以 `criterion_changed` 收场；一条关系变成
    // 函数性，之前没检出的冲突这轮就出来
    if let Some(was) = baseline {
        let mut t = state.pool.begin().await?;
        utopia_store::reasoning::reconcile_ontology(&mut t, kb_id, &was).await?;
        t.commit().await?;
    }

    let summary = serde_json::json!({
        "classes_created": created_classes,
        "classes_updated": updated_classes,
        "classes_key_taken": plan.classes.iter().filter(|c| c.disposition == Disposition::KeyTaken).count(),
        "relations_seen": plan.relations.len(),
        // 连上了几条逆 / 父属性。**报出来**——目标 IRI 不在这个库里时会静默跳过
        // （引用外部词汇表是常态），不给数就没人知道少连了多少
        "inverse_linked": linked_inv,
        "sub_property_linked": linked_sub,
        "relations_created": created_rels,
        // 词表自己让位的那些：不建，也不算冲突
        "relations_superseded": plan.relations.iter().filter(|r| r.disposition == Disposition::Superseded).count(),
        "relations_updated": updated_rels,
        "attributes_seen": plan.attributes.len(),
        "attributes_created": created_attrs,
        "attributes_updated": updated_attrs,
        "attributes_skipped": plan.attr_skips(),
        "classes_without_description": plan.classes_without_description,
        "functional_relations": plan.functional_relations,
        "unprojected": plan.unprojected.iter().take(30).collect::<Vec<_>>(),
        "triples": plan.triples,
    });
    let import_id = utopia_store::ontology::record_import(
        &state.pool,
        kb_id,
        &sha,
        filename,
        &format!("{format:?}").to_lowercase(),
        bytes.len() as i64,
        &summary,
        actor,
    )
    .await?;

    let _ = utopia_store::audit::record(
        &state.pool,
        Some(kb_id),
        actor,
        "ontology.imported",
        "kb",
        Some(kb_id),
        utopia_store::audit::via_token(summary, via_token),
    )
    .await;
    // 本体刚变过，向量都是陈的。**排任务而不是就地跑**：这一趟要嵌几千行，
    // 放在导入请求里，用户点完确认要多等六到八分钟。排不上也不要紧——
    // 索引是自愈的，下一个用到检索的人会补上
    let _ = utopia_store::jobs::enqueue(
        &state.pool,
        "embed_ontology",
        serde_json::json!({ "kb_id": kb_id }),
    )
    .await;

    Ok((import_id, plan))
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一份带单位、带单值声明的最小 TTL。
    ///
    /// **值类型用 `xsd:decimal`**：string 读回来是 `text`，而「没写值域」的兜底
    /// 也是 `text`——用它断言，缺了 `rdfs:range` 的导出照样能过，测的就不是那一件事了
    const TTL: &[u8] = br#"@prefix mes: <https://example.org/mes#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix utopia: <urn:utopia:ns:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .

mes:concept a owl:Class .

mes:concept_revenue
    a owl:DatatypeProperty, owl:FunctionalProperty ;
    rdfs:label "concept revenue" ;
    rdfs:domain mes:concept ;
    rdfs:range xsd:decimal ;
    utopia:unit "USD millions" .

mes:manager
    a owl:ObjectProperty ;
    rdfs:label "manager" ;
    rdfs:domain mes:concept ;
    rdfs:range mes:concept .
"#;

    /// 同一个文件，只是关系多了单值声明、单位改了说法、值类型换了
    const TTL_CHANGED: &[u8] = br#"@prefix mes: <https://example.org/mes#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix utopia: <urn:utopia:ns:> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .

mes:concept a owl:Class .

mes:concept_revenue
    a owl:DatatypeProperty ;
    rdfs:label "concept revenue" ;
    rdfs:domain mes:concept ;
    rdfs:range xsd:string ;
    utopia:unit "USD thousands" .

mes:manager
    a owl:ObjectProperty, owl:FunctionalProperty ;
    rdfs:label "manager" ;
    rdfs:domain mes:concept ;
    rdfs:range mes:concept .
"#;

    /// 只有属性、它的 domain 类**不在这个文件里**的那一份。    ///
    /// 这是常见情形：一份厂商的小词表挂在一套已经装好的本体上。
    /// 那套本体的类在库里，IRI 也在，但这份文件没有重说它。
    /// 属性是**新的**——前一份文件里没有它，所以它只能靠这一次导入建出来
    const TTL_PROPERTY_ONLY: &[u8] = br#"@prefix mes: <https://example.org/mes#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .

mes:concept_cost
    a owl:DatatypeProperty ;
    rdfs:label "concept cost" ;
    rdfs:domain mes:concept ;
    rdfs:range xsd:decimal .
"#;

    /// 把那条关系说成函数性的词表（对账那条测试用）
    const TTL_FUNCTIONAL: &[u8] = br#"@prefix mes: <https://example.org/mes#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .

mes:thing a owl:Class .

mes:salary
    a owl:ObjectProperty, owl:FunctionalProperty ;
    rdfs:label "salary" ;
    rdfs:domain mes:thing ;
    rdfs:range mes:thing .
"#;

    struct Fixture {
        pool: sqlx::PgPool,
        state: crate::state::AppState,
        org: Uuid,
        kb: Uuid,
        /// 往返测试要用的空库
        target: Uuid,
        user: Uuid,
    }

    /// 建两个库（源库与空库）与一个用户。**邮箱带上这次的用户 id**：同一个库跑
    /// 两遍时，上一次留下的账号还在，撞上「在职账号唯一」那条索引
    async fn fixture() -> anyhow::Result<Option<Fixture>> {
        let Some(url) = utopia_store::test_db::url() else {
            return Ok(None);
        };
        let pool = sqlx::PgPool::connect(&url).await?;
        utopia_store::db::migrate(&pool).await?;
        let (org, workspace, kb, target, user) = (
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
        );
        // Only locally generated UUIDs are interpolated into this fixture.
        sqlx::raw_sql(&format!(
            "INSERT INTO organizations(id,name) VALUES ('{org}','ontology-roundtrip');
             INSERT INTO workspaces(id,org_id,name) VALUES ('{workspace}','{org}','ontology-roundtrip');
             INSERT INTO knowledge_bases(id,workspace_id,name)
                 VALUES ('{kb}','{workspace}','ontology-roundtrip'),
                        ('{target}','{workspace}','ontology-roundtrip-empty');
             INSERT INTO users(id,org_id,email,password_hash,display_name)
                 VALUES ('{user}','{org}','roundtrip-{user}@example.test','x','roundtrip');"
        ))
        .execute(&pool)
        .await?;
        let dir = tempfile::tempdir()?;
        let config = utopia_core::config::AppConfig {
            data_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let search = std::sync::Arc::new(utopia_search::SearchIndex::open(
            &dir.path().join("search"),
        )?);
        Ok(Some(Fixture {
            state: crate::state::AppState::new(pool.clone(), &config, search, "test-only".into()),
            pool,
            org,
            kb,
            target,
            user,
        }))
    }

    /// 库里那条属性/关系（按 key）
    async fn property(
        pool: &sqlx::PgPool,
        kb: Uuid,
        key: &str,
    ) -> anyhow::Result<utopia_core::models::RelationType> {
        utopia_store::graph::relation_types(pool, kb)
            .await?
            .into_iter()
            .find(|r| r.key == key)
            .ok_or_else(|| anyhow::anyhow!("库里没有 {key}"))
    }

    /// 把一个库的本体导成 Turtle 字节
    async fn export_ontology(pool: &sqlx::PgPool, kb_id: Uuid) -> anyhow::Result<Vec<u8>> {
        let mut tx = pool.begin().await?;
        let classes = utopia_store::export::classes(&mut tx, kb_id).await?;
        let relations = utopia_store::export::relations(&mut tx, kb_id).await?;
        tx.commit().await?;
        let names = crate::rdf::Names::new(kb_id, None).map_err(anyhow::Error::msg)?;
        let vocab = crate::rdf::vocabulary(&names, &classes, &relations);
        let buf = crate::rdf::SharedBuf::default();
        let mut sink = crate::rdf::Sink::new(crate::rdf::Format::Turtle, buf.clone());
        for c in &classes {
            crate::rdf::emit_class(&mut sink, &vocab, c)?;
        }
        for r in &relations {
            crate::rdf::emit_relation(&mut sink, &vocab, r)?;
        }
        sink.finish()?;
        Ok(buf.take())
    }

    /// **单位要跟着走一趟**：导出端写 `utopia:unit`，导入端从前不读——
    /// 导出的本体带着单位，重新导入就没了
    #[tokio::test]
    async fn a_unit_survives_the_round_trip() -> anyhow::Result<()> {
        let Some(f) = fixture().await? else {
            return Ok(());
        };
        let run = async {
            apply(&f.state, f.kb, f.user, None, "unit.ttl", TTL).await?;
            let attr = property(&f.pool, f.kb, "concept_revenue").await?;
            assert_eq!(
                attr.unit.as_deref(),
                Some("USD millions"),
                "导入时要读出文件里写的单位"
            );

            // 导出去，再导入一个空库
            let exported = export_ontology(&f.pool, f.kb).await?;
            assert!(
                String::from_utf8_lossy(&exported).contains("utopia:unit"),
                "导出的文件要带着单位：\n{}",
                String::from_utf8_lossy(&exported)
            );
            apply(&f.state, f.target, f.user, None, "roundtrip.ttl", &exported).await?;
            let attr = property(&f.pool, f.target, "concept_revenue").await?;
            assert_eq!(attr.unit.as_deref(), Some("USD millions"), "单位要原样回来");
            Ok::<_, anyhow::Error>(())
        }
        .await;
        sqlx::query("DELETE FROM organizations WHERE id = $1")
            .bind(f.org)
            .execute(&f.pool)
            .await?;
        run
    }

    /// **重导入要照文件说的刷新**：值类型与单位照写，公理**声明了的照写、没说的
    /// 留在原样**。
    ///
    /// 从前重导入只更新标签与描述，值类型、单位与公理停在旧值上——而预览说的是
    /// 「会更新 N」。文件里改了声明，库里那条却还是旧的
    #[tokio::test]
    async fn a_reimport_refreshes_what_the_file_declares() -> anyhow::Result<()> {
        let Some(f) = fixture().await? else {
            return Ok(());
        };
        let run = async {
            apply(&f.state, f.kb, f.user, None, "first.ttl", TTL).await?;
            let attr = property(&f.pool, f.kb, "concept_revenue").await?;
            assert_eq!(attr.datatype.as_deref(), Some("number"));
            assert_eq!(attr.unit.as_deref(), Some("USD millions"));
            assert!(attr.functional, "文件说了单值，库里那条就是单值");

            // 同一个文件改了声明：值类型、单位变了，单值声明没了，关系多了单值
            apply(&f.state, f.kb, f.user, None, "second.ttl", TTL_CHANGED).await?;

            let attr = property(&f.pool, f.kb, "concept_revenue").await?;
            assert_eq!(attr.datatype.as_deref(), Some("text"), "值类型要跟着文件走");
            assert_eq!(
                attr.unit.as_deref(),
                Some("USD thousands"),
                "单位要跟着文件走"
            );
            // **文件不再说单值，不等于它「说了不是单值」**：OWL 没有否定式，
            // 沉默就是沉默。库里那条是人认下的（走的是「唯一性候选」），抹掉它
            // 是把文件没说的话当成了否决
            assert!(
                attr.functional,
                "文件没说的公理要留在原样，不能被抹成 false"
            );
            let rel = property(&f.pool, f.kb, "manager").await?;
            assert!(rel.functional, "关系新加的单值声明要落下去");
            Ok::<_, anyhow::Error>(())
        }
        .await;
        sqlx::query("DELETE FROM organizations WHERE id = $1")
            .bind(f.org)
            .execute(&f.pool)
            .await?;
        run
    }

    /// **属性要能挂在库里已有的类上。**
    ///
    /// 计划阶段把「文件里没有、但库里已经有」的类算作可解析（`resolvable` 里并进了
    /// `e_by_iri`），落库时却只查 `id_of`——那是**这次导入动过**的类。于是预览说
    /// 「会建」，落库时那条属性被悄悄丢掉：一份只声明属性的文件，导进一个已经有
    /// 那套本体的库，属性一条也进不去，而且摘要里连「跳过」都不报。
    ///
    /// 关系的 domain/range 两边都查（`id_of` 与 `existing_by_iri`），属性这边少查一处
    #[tokio::test]
    async fn an_attribute_lands_on_a_class_the_base_already_has() -> anyhow::Result<()> {
        let Some(f) = fixture().await? else {
            return Ok(());
        };
        let run = async {
            // 先把那个类装进库里
            apply(&f.state, f.kb, f.user, None, "vocab.ttl", TTL).await?;
            assert!(
                utopia_store::graph::entity_types(&f.pool, f.kb)
                    .await?
                    .iter()
                    .any(|c| c.iri.as_deref() == Some("https://example.org/mes#concept")),
                "那个类在库里，且带着 IRI"
            );

            // 再导一份只声明属性、不重说那个类的文件
            let (_id, plan) = apply(
                &f.state,
                f.kb,
                f.user,
                None,
                "vendor.ttl",
                TTL_PROPERTY_ONLY,
            )
            .await?;
            let planned = plan
                .attributes
                .iter()
                .find(|a| a.key == "concept_cost")
                .expect("计划里有那条属性");
            assert_ne!(planned.disposition, Disposition::KeyTaken, "计划说它要建");

            let attr = property(&f.pool, f.kb, "concept_cost").await?;
            assert_eq!(
                attr.datatype.as_deref(),
                Some("number"),
                "属性要真的落在库里已有的那个类上"
            );
            Ok::<_, anyhow::Error>(())
        }
        .await;
        sqlx::query("DELETE FROM organizations WHERE id = $1")
            .bind(f.org)
            .execute(&f.pool)
            .await?;
        run
    }

    /// **没变的东西不该动 `updated_at`**：短语绑定依据读它（0053），动一次就把那条
    /// 属性上的短语全送回复审。同一份文件再导一遍，什么都没变
    #[tokio::test]
    async fn a_reimport_that_changes_nothing_leaves_updated_at_alone() -> anyhow::Result<()> {
        let Some(f) = fixture().await? else {
            return Ok(());
        };
        let run = async {
            apply(&f.state, f.kb, f.user, None, "first.ttl", TTL).await?;
            let before: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
                "SELECT updated_at FROM relation_types WHERE kb_id = $1 AND key = 'concept_revenue'",
            )
            .bind(f.kb)
            .fetch_one(&f.pool)
            .await?;
            apply(&f.state, f.kb, f.user, None, "again.ttl", TTL).await?;
            let after: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
                "SELECT updated_at FROM relation_types WHERE kb_id = $1 AND key = 'concept_revenue'",
            )
            .bind(f.kb)
            .fetch_one(&f.pool)
            .await?;
            assert_eq!(before, after, "没变就不该动 updated_at");
            Ok::<_, anyhow::Error>(())
        }
        .await;
        sqlx::query("DELETE FROM organizations WHERE id = $1")
            .bind(f.org)
            .execute(&f.pool)
            .await?;
        run
    }

    /// **改公理就要重检一遍违规**（0062）。
    ///
    /// 一条关系变成函数性，之前没检出的冲突这轮就该出来：同一个主语挂了两个值，
    /// 公理说它只该有一个。公理是判据的一半，判据变了，检出结果就得跟着变——
    /// 否则「库里那条关系是单值的」与「库里没有一条冲突」会同时成立
    #[tokio::test]
    async fn an_axiom_change_rechecks_the_violations() -> anyhow::Result<()> {
        let Some(f) = fixture().await? else {
            return Ok(());
        };
        let run = async {
            // 一个类、一条还不函数的关系、两个实体、两条事实：同一个主语挂了两个值
            let thing = Uuid::now_v7();
            let salary = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO entity_types (id, kb_id, key, label, iri)
                 VALUES ($1, $2, 'thing', 'Thing', 'https://example.org/mes#thing')",
            )
            .bind(thing)
            .bind(f.kb)
            .execute(&f.pool)
            .await?;
            sqlx::query(
                "INSERT INTO relation_types (id, kb_id, key, label, temporal, functional, iri)
                 VALUES ($1, $2, 'salary', 'salary', 'state', FALSE, 'https://example.org/mes#salary')",
            )
            .bind(salary)
            .bind(f.kb)
            .execute(&f.pool)
            .await?;
            let mut subjects = Vec::new();
            for name in ["Alice", "Bob", "Carol"] {
                let id = Uuid::now_v7();
                sqlx::query(
                    "INSERT INTO entities (id, kb_id, type_id, canonical_name)
                     VALUES ($1, $2, $3, $4)",
                )
                .bind(id)
                .bind(f.kb)
                .bind(thing)
                .bind(name)
                .execute(&f.pool)
                .await?;
                subjects.push(id);
            }
            for object in &subjects[1..] {
                sqlx::query(
                    "INSERT INTO facts (id, kb_id, subject_id, predicate_id, object_id,
                                        valid_from, valid_from_precision)
                     VALUES ($1, $2, $3, $4, $5, '2026-01-01', 'day')",
                )
                .bind(Uuid::now_v7())
                .bind(f.kb)
                .bind(subjects[0])
                .bind(salary)
                .bind(object)
                .execute(&f.pool)
                .await?;
            }
            let before: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM axiom_violations WHERE kb_id = $1 AND kind = 'functional'",
            )
            .bind(f.kb)
            .fetch_one(&f.pool)
            .await?;
            assert_eq!(before, 0, "它还不函数性，没有冲突");

            // 导入一份说它是函数性的词表
            apply(&f.state, f.kb, f.user, None, "functional.ttl", TTL_FUNCTIONAL).await?;
            let after: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM axiom_violations
                  WHERE kb_id = $1 AND kind = 'functional' AND status = 'open'",
            )
            .bind(f.kb)
            .fetch_one(&f.pool)
            .await?;
            assert_eq!(after, 1, "公理变了，冲突就得重检一遍");
            Ok::<_, anyhow::Error>(())
        }
        .await;
        sqlx::query("DELETE FROM organizations WHERE id = $1")
            .bind(f.org)
            .execute(&f.pool)
            .await?;
        run
    }
}
