//! 端到端集成测试：建库 → 入库 → 搜索 → 标签 → 合集 → 回收站 → 统计。
//!
//! 这些断言刻意写在 crate 之外（`tests/`），因为要验证的是**对外行为**，
//! 而不是内部函数。其中 `trash_visibility_*` 系列是回归测试：曾经因为把
//! 「回收站不可见」写进了全文索引，导致显式打开回收站也搜不到条目。

use std::path::Path;

use chrono::Utc;
use serpent_core::{
    AssetFilter, AssetPatch, Availability, MediaKind, NewAsset, PortableRelativePath,
    SearchRequest, SortField, SortOrder,
};
use serpent_db::{Library, LocationKind};

/// 造一条资产并入库，返回 asset_id。
fn add(library: &Library, relative: &str, kind: MediaKind) -> String {
    let now = Utc::now();
    let new_asset = NewAsset {
        relative_path: PortableRelativePath::parse(relative).unwrap(),
        display_name: relative.rsplit('/').next().unwrap().to_string(),
        media_type: kind,
        byte_size: 1024,
        modified_at: now,
        created_at: now,
        content_hash: None,
    };
    serpent_db::upsert_asset(library, &new_asset, LocationKind::Linked, Some("F:/src"))
        .unwrap()
        .asset_id()
        .to_string()
}

fn request(text: Option<&str>) -> SearchRequest {
    SearchRequest {
        text: text.map(str::to_string),
        limit: 100,
        ..SearchRequest::default()
    }
}

fn find(library: &Library, request: &SearchRequest) -> Vec<String> {
    serpent_db::search(library, request)
        .unwrap()
        .into_iter()
        .map(|asset| asset.display_name)
        .collect()
}

#[test]
fn full_library_flow() {
    let temp = tempfile::tempdir().unwrap();
    let library = Library::create(temp.path()).unwrap();

    // 库刚建好时是空的，且各种查询都不应报错。
    assert_eq!(library.stats().unwrap().assets, 0);
    assert!(find(&library, &request(None)).is_empty());

    let hero = add(&library, "textures/hero.png", MediaKind::Image);
    let sword = add(&library, "textures/sword.png", MediaKind::Image);
    let clip = add(&library, "video/clip.mp4", MediaKind::Video);
    let notes = add(&library, "docs/说明.txt", MediaKind::Text);

    assert_eq!(library.stats().unwrap().assets, 4);

    // ---- 幂等性：同一路径重复入库不产生新行 ----
    let again = add(&library, "textures/hero.png", MediaKind::Image);
    assert_eq!(again, hero, "重复导入应命中同一条记录");
    assert_eq!(library.stats().unwrap().assets, 4);

    // ---- 全文：英文子串与中文 ----
    assert_eq!(find(&library, &request(Some("hero"))), vec!["hero.png"]);
    // 「说明」只有 2 个字符，走 LIKE 兜底；这一条必须能搜到。
    assert_eq!(find(&library, &request(Some("说明"))), vec!["说明.txt"]);
    // 3 字符的 trigram 子串。
    assert_eq!(find(&library, &request(Some("textures/sw"))), vec!["sword.png"]);

    // ---- 排除项 ----
    let mut excluded = request(Some("png -sword"));
    excluded.limit = 100;
    assert_eq!(find(&library, &excluded), vec!["hero.png"]);

    // ---- 类型 / 排序 / 分页 ----
    let mut images = request(None);
    images.filter = AssetFilter {
        kinds: vec![MediaKind::Image],
        ..AssetFilter::default()
    };
    let mut names = find(&library, &images);
    names.sort();
    assert_eq!(names, vec!["hero.png", "sword.png"]);

    let mut paged = request(None);
    paged.sort = SortField::Name;
    paged.order = SortOrder::Asc;
    paged.limit = 2;
    assert_eq!(find(&library, &paged).len(), 2);
    paged.offset = 2;
    assert_eq!(find(&library, &paged).len(), 2);
    paged.offset = 4;
    assert!(find(&library, &paged).is_empty());

    // ---- 元数据：评分 / 收藏 ----
    serpent_db::update_asset(
        &library,
        &hero,
        &AssetPatch {
            rating: Some(5),
            favorite: Some(true),
            description: Some(Some("主视觉".to_string())),
            ..AssetPatch::default()
        },
    )
    .unwrap();

    let mut favorites = request(None);
    favorites.filter = AssetFilter {
        favorite_only: true,
        ..AssetFilter::default()
    };
    assert_eq!(find(&library, &favorites), vec!["hero.png"]);

    let mut top_rated = request(None);
    top_rated.filter = AssetFilter {
        min_rating: Some(4),
        ..AssetFilter::default()
    };
    assert_eq!(find(&library, &top_rated), vec!["hero.png"]);

    // 描述参与全文索引。
    assert_eq!(find(&library, &request(Some("主视觉"))), vec!["hero.png"]);

    // ---- 标签 ----
    serpent_db::tag_assets(
        &library,
        &[hero.clone(), sword.clone()],
        &["Hero".to_string(), "art".to_string()],
    )
    .unwrap();
    let tags = serpent_db::list_tags(&library).unwrap();
    assert_eq!(tags.len(), 2);
    assert!(tags.iter().all(|tag| tag.asset_count == 2));

    // 标签名大小写不敏感。
    serpent_db::tag_assets(&library, &[clip.clone()], &["hero".to_string()]).unwrap();
    assert_eq!(
        serpent_db::list_tags(&library).unwrap().len(),
        2,
        "hero 与 Hero 应当是同一个标签"
    );

    let mut tagged = request(None);
    tagged.filter = AssetFilter {
        tags_all: vec!["hero".to_string()],
        ..AssetFilter::default()
    };
    let mut tagged_names = find(&library, &tagged);
    tagged_names.sort();
    assert_eq!(tagged_names, vec!["clip.mp4", "hero.png", "sword.png"]);

    let mut any_tag = request(None);
    any_tag.filter = AssetFilter {
        tags_any: vec!["art".to_string()],
        ..AssetFilter::default()
    };
    let mut any_names = find(&library, &any_tag);
    any_names.sort();
    assert_eq!(any_names, vec!["hero.png", "sword.png"]);

    // 标签参与全文索引，且改标签后立即生效。
    assert_eq!(find(&library, &request(Some("art"))).len(), 2);

    // ---- 合集：支持 id 与唯一名字两种引用 ----
    let collection_id = serpent_db::create_collection(&library, "启动页", None, None).unwrap();
    serpent_db::add_to_collection(&library, &collection_id, &[hero.clone(), notes.clone()])
        .unwrap();
    assert_eq!(
        serpent_db::resolve_collection(&library, "启动页").unwrap(),
        collection_id
    );
    assert_eq!(
        serpent_db::resolve_collection(&library, &collection_id).unwrap(),
        collection_id
    );
    assert!(serpent_db::resolve_collection(&library, "不存在的合集").is_err());

    let mut in_collection = request(None);
    in_collection.filter = AssetFilter {
        collection_id: Some(collection_id.clone()),
        ..AssetFilter::default()
    };
    let mut collection_names = find(&library, &in_collection);
    collection_names.sort();
    assert_eq!(collection_names, vec!["hero.png", "说明.txt"]);

    // ---- 回收站可见性（回归测试）----
    serpent_db::trash_assets(&library, &[sword.clone()]).unwrap();

    // 默认看不见。
    assert_eq!(find(&library, &request(None)).len(), 3);
    assert_eq!(find(&library, &request(Some("sword"))).len(), 0);

    // 显式打开回收站必须能看见，且**全文搜索也要能命中**。
    let mut with_trash = request(Some("sword"));
    with_trash.filter = AssetFilter {
        include_trashed: true,
        ..AssetFilter::default()
    };
    assert_eq!(
        find(&library, &with_trash),
        vec!["sword.png"],
        "打开回收站后全文搜索必须能命中已删除条目"
    );

    let mut trash_only = request(None);
    trash_only.filter = AssetFilter {
        trashed_only: true,
        ..AssetFilter::default()
    };
    assert_eq!(find(&library, &trash_only), vec!["sword.png"]);

    assert_eq!(library.stats().unwrap().trashed, 1);

    // 恢复后重新可见。
    serpent_db::restore_assets(&library, &[sword.clone()]).unwrap();
    assert_eq!(find(&library, &request(Some("sword"))), vec!["sword.png"]);
    assert_eq!(library.stats().unwrap().trashed, 0);

    // ---- 彻底删除会连带清掉标签关联 ----
    // 注意：标签列表按 name_folded 排序，"art" 排在 "Hero" 前面，
    // 所以这里必须按名字查找，不能用下标。
    let hero_tag_count = |library: &Library| {
        serpent_db::list_tags(library)
            .unwrap()
            .into_iter()
            .find(|tag| tag.name.eq_ignore_ascii_case("hero"))
            .expect("hero 标签应当存在")
            .asset_count
    };
    assert_eq!(hero_tag_count(&library), 3);
    serpent_db::trash_assets(&library, &[clip.clone()]).unwrap();
    serpent_db::purge_assets(&library, &[clip.clone()]).unwrap();
    assert_eq!(library.stats().unwrap().assets, 3);
    assert_eq!(hero_tag_count(&library), 2, "purge 后标签计数应回落");

    // ---- 搜索索引全量重建后结果一致 ----
    let before = find(&library, &request(Some("hero")));
    serpent_db::rebuild_search_index(&library).unwrap();
    assert_eq!(find(&library, &request(Some("hero"))), before);

    // ---- 统计 ----
    let stats = library.stats().unwrap();
    assert_eq!(stats.assets, 3);
    assert_eq!(stats.tags, 2);
    assert_eq!(stats.collections, 1);
    assert!(stats
        .by_kind
        .iter()
        .any(|(kind, count)| *kind == MediaKind::Image && *count == 2));
}

#[test]
fn verify_reports_missing_files_without_mutating_anything() {
    let temp = tempfile::tempdir().unwrap();
    let library = Library::create(temp.path()).unwrap();
    let asset_id = add(&library, "gone.png", MediaKind::Image);

    // linked 模式：source_root 指向不存在的目录，文件必然缺失。
    let report = library.verify().unwrap();
    assert!(report.sqlite_ok);
    assert_eq!(report.checked_assets, 1);
    assert_eq!(report.missing_asset_ids, vec![asset_id.clone()]);
    assert!(!report.is_healthy());

    // 校验不得有副作用：可用性标记与行数都不应变化。
    let asset = serpent_db::get_many(&library, &[asset_id]).unwrap().pop().unwrap();
    assert_eq!(asset.availability, Availability::Available);
    assert_eq!(library.stats().unwrap().assets, 1);
}

#[test]
fn reopening_a_library_keeps_data() {
    let temp = tempfile::tempdir().unwrap();
    {
        let library = Library::create(temp.path()).unwrap();
        add(&library, "a.png", MediaKind::Image);
        serpent_db::ensure_tag(&library, "已归档").unwrap();
    }
    // 重新打开（进程重启语义）。
    let library = Library::open(temp.path()).unwrap();
    assert_eq!(library.stats().unwrap().assets, 1);
    assert_eq!(serpent_db::list_tags(&library).unwrap().len(), 1);
    assert!(serpent_db::path_exists(&library, "a.png").unwrap());
}

#[test]
fn refuses_to_open_uninitialized_or_newer_library() {
    let temp = tempfile::tempdir().unwrap();

    // 空目录：不隐式建库，直接报错。
    // 用 match 而不是 unwrap_err()：错误分支才是要断言的路径。
    let error = match Library::open(temp.path()) {
        Ok(_) => panic!("空目录不应能打开资源库"),
        Err(error) => error,
    };
    assert!(
        format!("{error}").contains("没有找到"),
        "实际错误：{error}"
    );

    // schema 版本比本程序新：拒绝打开，避免带着缺列的风险写坏数据。
    let library = Library::create(temp.path()).unwrap();
    library
        .set_meta("schema_version", &(serpent_db::SCHEMA_VERSION + 1).to_string())
        .unwrap();
    drop(library);

    let error = match Library::open(temp.path()) {
        Ok(_) => panic!("schema 版本过新时不应能打开资源库"),
        Err(error) => error,
    };
    assert!(
        format!("{error}").contains("schema 版本"),
        "实际错误：{error}"
    );
}

#[test]
fn library_layout_is_stable() {
    let temp = tempfile::tempdir().unwrap();
    let library = Library::create(temp.path()).unwrap();

    // 数据必须落在 .serpent-rs/ 下，且 Assets/ 与 thumbnails/ 就位。
    assert!(Path::new(&Library::database_path(library.root())).exists());
    assert!(library.root().join(".serpent-rs").is_dir());
    assert!(library.assets_dir().is_dir());
    assert!(library.thumbnails_dir().is_dir());

    // 刻意不用原项目的 `.serpent/`：误指向真实 Serpent 库时不会破坏它。
    assert!(!library.root().join(".serpent").exists());
}

/// 回归：缩略图候选查询曾经只认 `image`，导致视频/音频永远拿不到封面 ——
/// 解码路由明明支持它们，是查询这一侧把它们挡在外面。
#[test]
fn file_records_can_select_multiple_media_kinds() {
    let temp = tempfile::tempdir().unwrap();
    let library = Library::create(temp.path()).unwrap();

    add(&library, "a.png", MediaKind::Image);
    add(&library, "b.mp4", MediaKind::Video);
    add(&library, "c.wav", MediaKind::Audio);
    add(&library, "d.fbx", MediaKind::Model);

    // 单个类型仍然可用。
    let images = serpent_db::list_file_records(&library, Some(&[MediaKind::Image]), false).unwrap();
    assert_eq!(images.len(), 1);

    // 多种类型：缩略图管线要同时拿到图片、视频、音频。
    let thumbnailable = serpent_db::list_file_records(
        &library,
        Some(&[MediaKind::Image, MediaKind::Video, MediaKind::Audio]),
        false,
    )
    .unwrap();
    let mut kinds: Vec<&str> = thumbnailable.iter().map(|r| r.media_type.as_str()).collect();
    kinds.sort_unstable();
    assert_eq!(kinds, vec!["audio", "image", "video"]);

    // 空清单必须返回空，而不是退化成「不过滤」。
    assert!(serpent_db::list_file_records(&library, Some(&[]), false)
        .unwrap()
        .is_empty());

    // 全部类型。
    assert_eq!(
        serpent_db::list_file_records(&library, None, false).unwrap().len(),
        4
    );
}
