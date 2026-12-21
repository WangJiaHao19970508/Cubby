//! 命令行界面定义。
//!
//! 所有参数解析集中在这一层，命令实现只接收结构化参数，不直接读 `argv`。

use clap::{Args, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "serpent",
    version,
    about = "Serpent（Rust 版）：数字资产管理命令行工具",
    long_about = "面向游戏美术 / 影视后期 / 平面动效设计师的本地素材库管理工具。\n\
                  索引、搜索、打标签、分类、生成缩略图，全部在本地完成，不联网、不上传。"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// 创建新的资源库
    Init(LibraryArg),

    /// 导入文件或目录
    Import(ImportArgs),

    /// 从 Eagle 资源库迁移
    ImportEagle(MigrateArgs),

    /// 从 Billfish 资源库迁移
    ImportBillfish(MigrateArgs),

    /// 列出资产
    List(QueryArgs),

    /// 全文搜索
    Search(SearchArgs),

    /// 修改资产的评分 / 收藏 / 描述等元数据
    Set(SetArgs),

    /// 把资产移入回收站
    Trash(IdArgs),

    /// 从回收站恢复资产
    Restore(IdArgs),

    /// 彻底删除回收站中的资产记录
    Purge(IdArgs),

    /// 标签管理
    Tag(TagArgs),

    /// 合集管理
    Collection(CollectionArgs),

    /// 生成缩略图
    Thumb(ThumbArgs),

    /// 显示资源库信息与统计
    Info(LibraryArg),

    /// 校验资源库完整性
    Verify(LibraryArg),

    /// 检测重复内容
    Dedupe(DedupeArgs),

    /// 列出已登记的扫描根
    Roots(LibraryArg),

    /// 重建全文索引
    Reindex(LibraryArg),
}

#[derive(Debug, Args)]
pub struct LibraryArg {
    /// 资源库根目录
    #[arg(value_name = "LIBRARY")]
    pub library: String,

    /// 以 JSON 输出
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct ImportArgs {
    /// 资源库根目录
    #[arg(value_name = "LIBRARY")]
    pub library: String,

    /// 要导入的文件或目录，可给多个
    #[arg(value_name = "SOURCE", required = true)]
    pub sources: Vec<String>,

    /// 把文件复制进资源库（默认只索引，文件留在原地）
    #[arg(long)]
    pub copy: bool,

    /// 给导入内容加一层路径前缀，用于区分多个来源目录
    #[arg(long, value_name = "NAME")]
    pub prefix: Option<String>,

    /// 不递归进入子目录
    #[arg(long)]
    pub no_recursive: bool,

    /// 包含以 . 开头的隐藏文件
    #[arg(long)]
    pub include_hidden: bool,

    /// 跳过无法识别的格式（媒体类型为 other）
    #[arg(long)]
    pub only_known: bool,

    /// 计算内容哈希（更慢，但支持精确去重）
    #[arg(long)]
    pub hash: bool,

    /// 导入后立即生成缩略图
    #[arg(long)]
    pub thumb: bool,

    /// 缩略图长边像素
    #[arg(long, value_name = "PX", default_value_t = 512)]
    pub max_edge: u32,

    /// 以 JSON 输出
    #[arg(long)]
    pub json: bool,
}

/// 外部资源库迁移参数，`import-eagle` / `import-billfish` 共用。
#[derive(Debug, Args)]
pub struct MigrateArgs {
    /// 资源库根目录
    #[arg(value_name = "LIBRARY")]
    pub library: String,

    /// 来源库根目录
    #[arg(value_name = "SOURCE_LIBRARY")]
    pub source: String,

    /// 把来源文件复制进资源库（默认只索引，文件留在原地）
    #[arg(long)]
    pub copy: bool,

    /// 只统计将要导入的内容，不写入资源库
    #[arg(long)]
    pub dry_run: bool,

    /// 导入后生成缩略图（来源库自带预览图的会直接复用）
    #[arg(long)]
    pub thumb: bool,

    /// 缩略图长边像素
    #[arg(long, value_name = "PX", default_value_t = 512)]
    pub max_edge: u32,

    /// 不迁移标签
    #[arg(long)]
    pub no_tags: bool,

    /// 不迁移文件夹为合集
    #[arg(long)]
    pub no_collections: bool,

    /// 以 JSON 输出
    #[arg(long)]
    pub json: bool,
}

/// 过滤与分页参数，`list` / `search` 共用。
#[derive(Debug, Args, Clone)]
pub struct FilterArgs {
    /// 媒体类型：image / video / audio / text / model / document / font / other
    #[arg(long = "kind", value_name = "KIND", value_delimiter = ',')]
    pub kinds: Vec<String>,

    /// 扩展名，可带点（png / .png 都行）
    #[arg(long = "ext", value_name = "EXT", value_delimiter = ',')]
    pub extensions: Vec<String>,

    /// 必须同时具备这些标签
    #[arg(long = "tag", value_name = "TAG", value_delimiter = ',')]
    pub tags: Vec<String>,

    /// 至少具备其中一个标签
    #[arg(long = "any-tag", value_name = "TAG", value_delimiter = ',')]
    pub any_tags: Vec<String>,

    /// 限定在某个合集内（可给 id 或唯一的名字）
    #[arg(long, value_name = "REF")]
    pub collection: Option<String>,

    /// 限定在某个目录前缀之下
    #[arg(long, value_name = "PREFIX")]
    pub folder: Option<String>,

    /// 最低评分（0–5）
    #[arg(long, value_name = "0-5")]
    pub rating: Option<u8>,

    /// 只看收藏
    #[arg(long)]
    pub favorite: bool,

    /// 最小宽度
    #[arg(long, value_name = "PX")]
    pub min_width: Option<u32>,

    /// 最小高度
    #[arg(long, value_name = "PX")]
    pub min_height: Option<u32>,

    /// 最小长边
    #[arg(long, value_name = "PX")]
    pub min_long_edge: Option<u32>,

    /// 只看回收站
    #[arg(long)]
    pub trash: bool,

    /// 结果中一并包含回收站条目
    #[arg(long)]
    pub with_trash: bool,

    /// 只看文件已丢失的条目
    #[arg(long)]
    pub missing: bool,

    /// 排序字段：name / modified / created / size / long_edge / duration / rating
    #[arg(long, value_name = "FIELD", default_value = "name")]
    pub sort: String,

    /// 倒序
    #[arg(long)]
    pub desc: bool,

    /// 最多返回多少条
    #[arg(long, value_name = "N", default_value_t = 100)]
    pub limit: u32,

    /// 跳过前多少条
    #[arg(long, value_name = "N", default_value_t = 0)]
    pub offset: u32,

    /// 以 JSON 输出
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct QueryArgs {
    /// 资源库根目录
    #[arg(value_name = "LIBRARY")]
    pub library: String,

    #[command(flatten)]
    pub filter: FilterArgs,
}

#[derive(Debug, Args)]
pub struct SearchArgs {
    /// 资源库根目录
    #[arg(value_name = "LIBRARY")]
    pub library: String,

    /// 关键词，多个词之间是「都要满足」
    ///
    /// 想排除某个词有两种写法：用 `--exclude 词`，或在关键词前加 `--` 再写 `-词`
    /// （例如 `serpent search LIB -- hero -draft`）。后者必须用 `--` 分隔，
    /// 否则 `-draft` 会被当成命令行选项。
    #[arg(value_name = "QUERY", required = true)]
    pub query: Vec<String>,

    /// 排除包含该词的条目，可重复
    #[arg(long, value_name = "TERM")]
    pub exclude: Vec<String>,

    #[command(flatten)]
    pub filter: FilterArgs,
}

#[derive(Debug, Args)]
pub struct SetArgs {
    /// 资源库根目录
    #[arg(value_name = "LIBRARY")]
    pub library: String,

    /// 要修改的资产 id，可给多个
    #[arg(long = "id", value_name = "ID", value_delimiter = ',', required = true)]
    pub asset_ids: Vec<String>,

    /// 评分 0–5
    #[arg(long, value_name = "0-5")]
    pub rating: Option<u8>,

    /// 标记为收藏
    #[arg(long, conflicts_with = "unfavorite")]
    pub favorite: bool,

    /// 取消收藏
    #[arg(long)]
    pub unfavorite: bool,

    /// 描述文本
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,

    /// 作者
    #[arg(long, value_name = "NAME")]
    pub author: Option<String>,

    /// 来源链接
    #[arg(long, value_name = "URL")]
    pub source_url: Option<String>,

    /// 清空指定字段，可重复：description / author / source-url
    #[arg(long = "clear", value_name = "FIELD", value_delimiter = ',')]
    pub clear: Vec<String>,

    /// 以 JSON 输出
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct IdArgs {
    /// 资源库根目录
    #[arg(value_name = "LIBRARY")]
    pub library: String,

    /// 资产 id，可给多个
    #[arg(long = "id", value_name = "ID", value_delimiter = ',', required = true)]
    pub asset_ids: Vec<String>,

    /// 以 JSON 输出
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct TagArgs {
    #[command(subcommand)]
    pub action: TagAction,
}

#[derive(Debug, Subcommand)]
pub enum TagAction {
    /// 给资产打标签
    Add {
        #[arg(value_name = "LIBRARY")]
        library: String,
        /// 资产 id（可先用 list/search 查询）
        #[arg(long = "id", value_name = "ID", value_delimiter = ',', required = true)]
        asset_ids: Vec<String>,
        /// 标签名
        #[arg(value_name = "TAG", required = true)]
        tags: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    /// 去掉资产上的标签
    Remove {
        #[arg(value_name = "LIBRARY")]
        library: String,
        #[arg(long = "id", value_name = "ID", value_delimiter = ',', required = true)]
        asset_ids: Vec<String>,
        #[arg(value_name = "TAG", required = true)]
        tags: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    /// 列出全部标签
    List {
        #[arg(value_name = "LIBRARY")]
        library: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
pub struct CollectionArgs {
    #[command(subcommand)]
    pub action: CollectionAction,
}

#[derive(Debug, Subcommand)]
pub enum CollectionAction {
    /// 新建合集
    Create {
        #[arg(value_name = "LIBRARY")]
        library: String,
        #[arg(value_name = "NAME")]
        name: String,
        /// 父合集 id 或名字
        #[arg(long, value_name = "REF")]
        parent: Option<String>,
        #[arg(long, value_name = "TEXT")]
        description: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 列出合集
    List {
        #[arg(value_name = "LIBRARY")]
        library: String,
        #[arg(long)]
        json: bool,
    },
    /// 把资产加入合集
    Add {
        #[arg(value_name = "LIBRARY")]
        library: String,
        /// 合集 id 或唯一的名字
        #[arg(value_name = "COLLECTION")]
        collection: String,
        #[arg(long = "id", value_name = "ID", value_delimiter = ',', required = true)]
        asset_ids: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    /// 把资产移出合集
    Remove {
        #[arg(value_name = "LIBRARY")]
        library: String,
        #[arg(value_name = "COLLECTION")]
        collection: String,
        #[arg(long = "id", value_name = "ID", value_delimiter = ',', required = true)]
        asset_ids: Vec<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
pub struct ThumbArgs {
    /// 资源库根目录
    #[arg(value_name = "LIBRARY")]
    pub library: String,

    /// 为所有资产重建缩略图（默认只补缺失的）
    #[arg(long)]
    pub all: bool,

    /// 缩略图长边像素
    #[arg(long, value_name = "PX", default_value_t = 512)]
    pub max_edge: u32,

    /// 最多处理多少条
    #[arg(long, value_name = "N")]
    pub limit: Option<u32>,

    /// 以 JSON 输出
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct DedupeArgs {
    /// 资源库根目录
    #[arg(value_name = "LIBRARY")]
    pub library: String,

    /// 把重复项移入回收站（默认只报告，不改动数据）
    #[arg(long)]
    pub apply: bool,

    /// 以 JSON 输出
    #[arg(long)]
    pub json: bool,
}
