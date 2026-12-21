/*
 * Serpent/Cubby FBX → 网格桥接。
 *
 * 与 ufbx.c 一起编译（ufbx 为 MIT，见 ufbx.h 顶部），把一份 FBX 解析成
 * 扁平的、Rust 侧可直接拷贝的网格数据。设计参考上游 Serpent 的
 * scripts/ufbx-bridge.c，但只保留本地查看器真正需要的部分：
 *   - 顶点：位置 / 法线 / UV（按"角"展开，逐三角面引用）
 *   - 每三角面一个材质索引
 *   - 材质：基色 / 金属度 / 粗糙度 / 基色贴图索引
 *   - 贴图：内嵌字节 或 相对文件名
 * 节点变换（geometry_to_world）在 C 侧直接烘焙进顶点，因此输出是"世界空间"、
 * 无需 Rust 侧再处理层级；FBX 的 Y-up / 米 空间转换由 ufbx 的
 * UFBX_SPACE_CONVERSION_MODIFY_GEOMETRY 完成。
 *
 * 结果里的字符串指针（材质名、贴图相对路径）指向内部持有的 ufbx_scene，
 * 只有调用 serpent_fbx_free 之后才失效。
 */
#ifndef SERPENT_FBX_BRIDGE_H
#define SERPENT_FBX_BRIDGE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct {
	float base_color[4];
	float metallic;
	float roughness;
	/* 上游 scenes.textures[] 的下标；-1 表示没有基色贴图。 */
	int32_t base_color_texture;
	/* NUL 结尾，归属内部 scene。 */
	const char *name;
} serpent_fbx_material;

typedef struct {
	/* 内嵌贴图字节；没有则为 NULL。 */
	const uint8_t *data;
	size_t size;
	/* 相对文件名（可能为空串），归属内部 scene。 */
	const char *relative_filename;
} serpent_fbx_texture;

typedef struct {
	float *positions;   /* 3 * vertex_count，世界空间 */
	float *normals;     /* 3 * vertex_count，缺法线时全 0 */
	float *uvs;         /* 2 * vertex_count，缺 UV 时全 0 */
	uint32_t vertex_count;
	uint8_t has_normals;
	uint8_t has_uvs;
	uint8_t _pad[2];

	uint32_t *triangles;    /* 3 * triangle_count，下标指向顶点（角） */
	uint32_t *tri_material; /* triangle_count，(uint32_t)-1 表示无材质 */
	uint32_t triangle_count;

	serpent_fbx_material *materials;
	uint32_t material_count;

	serpent_fbx_texture *textures;
	uint32_t texture_count;

	/* 内部持有：ufbx_scene*，由 serpent_fbx_free 释放。 */
	void *owned_scene;
} serpent_fbx_result;

/* 解析 FBX。成功返回 1 并填好 out；失败返回 0 并写 err（可传 NULL）。 */
int serpent_fbx_load(const uint8_t *data, size_t size, serpent_fbx_result *out,
                     char *err, size_t err_cap);

/* 释放一次成功加载申请的全部内存。对已清零的 struct 也安全。 */
void serpent_fbx_free(serpent_fbx_result *out);

#ifdef __cplusplus
}
#endif

#endif /* SERPENT_FBX_BRIDGE_H */
