/* 见 fbx_bridge.h 顶部说明。 */

#include "fbx_bridge.h"

#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "ufbx.h"

static void write_err(char *err, size_t cap, const char *message)
{
	if (err != NULL && cap > 0) {
		snprintf(err, cap, "%s", message);
	}
}

static int32_t material_scene_index(const ufbx_scene *scene, const ufbx_material *material)
{
	if (material == NULL) return -1;
	for (size_t i = 0; i < scene->materials.count; i++) {
		if (scene->materials.data[i] == material) return (int32_t)i;
	}
	return -1;
}

static int32_t texture_scene_index(const ufbx_scene *scene, const ufbx_texture *texture)
{
	if (texture == NULL) return -1;
	for (size_t i = 0; i < scene->textures.count; i++) {
		if (scene->textures.data[i] == texture) return (int32_t)i;
	}
	return -1;
}

void serpent_fbx_free(serpent_fbx_result *out)
{
	if (out == NULL) return;
	free(out->positions);
	free(out->normals);
	free(out->uvs);
	free(out->triangles);
	free(out->tri_material);
	free(out->materials);
	free(out->textures);
	if (out->owned_scene != NULL) {
		ufbx_free_scene((ufbx_scene *)out->owned_scene);
	}
	memset(out, 0, sizeof(*out));
}

int serpent_fbx_load(const uint8_t *data, size_t size, serpent_fbx_result *out,
                     char *err, size_t err_cap)
{
	if (out == NULL) return 0;
	memset(out, 0, sizeof(*out));
	if (data == NULL || size == 0) {
		write_err(err, err_cap, "空文件");
		return 0;
	}

	ufbx_load_opts opts;
	memset(&opts, 0, sizeof(opts));
	/* 预览只需要静态几何：动画、骨骼求值都可能制造额外的原生工作负载。 */
	opts.ignore_animation = true;
	opts.evaluate_skinning = false;
	opts.evaluate_caches = false;
	/* 把坐标轴/单位转换直接烘焙进顶点，输出即世界空间的 Y-up 米。 */
	opts.space_conversion = UFBX_SPACE_CONVERSION_MODIFY_GEOMETRY;
	/* 文件缺法线时补一份，查看器才能平滑/平面着色。 */
	opts.generate_missing_normals = true;
	/* 损坏索引必须报错，不能留到展开顶点时才访问。 */
	opts.index_error_handling = UFBX_INDEX_ERROR_HANDLING_ABORT_LOADING;
	opts.temp_allocator.memory_limit = (size_t)512 * 1024 * 1024;
	opts.result_allocator.memory_limit = (size_t)512 * 1024 * 1024;

	ufbx_error uerr;
	ufbx_scene *scene = ufbx_load_memory(data, size, &opts, &uerr);
	if (scene == NULL) {
		char detail[512];
		detail[0] = '\0';
		ufbx_format_error(detail, sizeof(detail), &uerr);
		write_err(err, err_cap, detail[0] != '\0' ? detail : "ufbx 解析失败");
		return 0;
	}
	out->owned_scene = scene;

	/* ---- 统计顶点 / 三角面 ---- */
	size_t vertex_count = 0, triangle_count = 0;
	bool has_normal = false, has_uv = false;
	for (size_t i = 0; i < scene->nodes.count; i++) {
		const ufbx_node *node = scene->nodes.data[i];
		const ufbx_mesh *mesh = node->mesh;
		if (mesh == NULL || mesh->num_indices == 0) continue;
		if (vertex_count > UINT32_MAX - mesh->num_indices) {
			write_err(err, err_cap, "模型顶点超出 32 位");
			serpent_fbx_free(out);
			return 0;
		}
		vertex_count += mesh->num_indices;
		for (size_t f = 0; f < mesh->faces.count; f++) {
			ufbx_face face = mesh->faces.data[f];
			if (face.num_indices < 3) continue;
			if (face.index_begin >= mesh->num_indices ||
			    face.num_indices > mesh->num_indices - face.index_begin ||
			    triangle_count > UINT32_MAX - ((size_t)face.num_indices - 2)) {
				write_err(err, err_cap, "FBX 面索引或三角面数量无效");
				serpent_fbx_free(out);
				return 0;
			}
			triangle_count += (size_t)(face.num_indices - 2);
		}
		if (mesh->vertex_normal.exists && mesh->vertex_normal.indices.data) has_normal = true;
		if (mesh->vertex_uv.exists && mesh->vertex_uv.indices.data) has_uv = true;
	}
	/* 展开后每个角有位置/法线/UV，还有索引和后续的 GPU 顶点副本。
	 * 不把 32 位计数上限误当成可安全预览：超高密度模型直接给出错误。
	 * ufbx 自身的 512 MiB 临时/结果分配闸门仍然保留。 */
	const size_t preview_vertex_limit = 4000000;
	const size_t preview_triangle_limit = 8000000;
	if (vertex_count > preview_vertex_limit || triangle_count > preview_triangle_limit) {
		write_err(err, err_cap, "模型过大：预览最多支持 400 万展开顶点、800 万三角面；请先简化模型");
		serpent_fbx_free(out);
		return 0;
	}
	if (vertex_count > UINT32_MAX || triangle_count > UINT32_MAX) {
		write_err(err, err_cap, "模型过大（顶点或三角面超出 32 位）");
		serpent_fbx_free(out);
		return 0;
	}

	out->vertex_count = (uint32_t)vertex_count;
	out->triangle_count = (uint32_t)triangle_count;
	out->has_normals = has_normal ? 1 : 0;
	out->has_uvs = has_uv ? 1 : 0;

	/* +1 是为了 vertex_count / triangle_count 为 0 时 calloc 也不会返回 NULL。 */
	out->positions = (float *)calloc((size_t)vertex_count * 3 + 1, sizeof(float));
	out->normals = (float *)calloc((size_t)vertex_count * 3 + 1, sizeof(float));
	out->uvs = (float *)calloc((size_t)vertex_count * 2 + 1, sizeof(float));
	out->triangles = (uint32_t *)calloc((size_t)triangle_count * 3 + 1, sizeof(uint32_t));
	out->tri_material = (uint32_t *)malloc((size_t)triangle_count * sizeof(uint32_t) + 1);
	if (out->positions == NULL || out->normals == NULL || out->uvs == NULL ||
	    out->triangles == NULL || out->tri_material == NULL) {
		write_err(err, err_cap, "内存不足");
		serpent_fbx_free(out);
		return 0;
	}
	for (size_t i = 0; i < triangle_count; i++) out->tri_material[i] = UINT32_MAX;

	/* ---- 逐节点展开几何（烘焙世界变换） ---- */
	size_t vbase = 0, tbase = 0;
	for (size_t i = 0; i < scene->nodes.count; i++) {
		const ufbx_node *node = scene->nodes.data[i];
		const ufbx_mesh *mesh = node->mesh;
		if (mesh == NULL || mesh->num_indices == 0) continue;
		const ufbx_matrix world = node->geometry_to_world;
		const size_t corners = mesh->num_indices;
		const bool mesh_has_normal = mesh->vertex_normal.exists && mesh->vertex_normal.indices.data;
		const bool mesh_has_uv = mesh->vertex_uv.exists && mesh->vertex_uv.indices.data;
		const ufbx_vertex_vec3 *pos = &mesh->vertex_position;
		const ufbx_vertex_vec3 *nor = &mesh->vertex_normal;
		const ufbx_vertex_vec2 *uv = &mesh->vertex_uv;
		if (!pos->exists || pos->values.data == NULL || pos->indices.data == NULL ||
		    (mesh_has_normal && nor->values.data == NULL) ||
		    (mesh_has_uv && uv->values.data == NULL)) {
			write_err(err, err_cap, "FBX 缺少有效的顶点属性");
			serpent_fbx_free(out);
			return 0;
		}

		for (size_t c = 0; c < corners; c++) {
			ufbx_vec3 p = ufbx_get_vertex_vec3(pos, c);
			ufbx_vec3 wp = ufbx_transform_position(&world, p);
			size_t o = (vbase + c) * 3;
			out->positions[o + 0] = (float)wp.x;
			out->positions[o + 1] = (float)wp.y;
			out->positions[o + 2] = (float)wp.z;
			if (mesh_has_normal) {
				ufbx_vec3 n = ufbx_get_vertex_vec3(nor, c);
				ufbx_vec3 wn = ufbx_transform_direction(&world, n);
				out->normals[o + 0] = (float)wn.x;
				out->normals[o + 1] = (float)wn.y;
				out->normals[o + 2] = (float)wn.z;
			}
			if (mesh_has_uv) {
				ufbx_vec2 t = ufbx_get_vertex_vec2(uv, c);
				out->uvs[(vbase + c) * 2 + 0] = (float)t.x;
				/* FBX 的 UV 原点在左下，查看器按左上采样，翻转 V。 */
				out->uvs[(vbase + c) * 2 + 1] = 1.0f - (float)t.y;
			}
		}

		/* 面 → 材质局部下标（按 material_parts 归类，与上游一致）。 */
		uint32_t *face_mat = NULL;
		if (mesh->faces.count > 0) {
			face_mat = (uint32_t *)malloc(mesh->faces.count * sizeof(uint32_t));
			if (face_mat == NULL) {
				write_err(err, err_cap, "内存不足");
				serpent_fbx_free(out);
				return 0;
			}
			for (size_t f = 0; f < mesh->faces.count; f++) face_mat[f] = UINT32_MAX;
			for (size_t p = 0; p < mesh->material_parts.count; p++) {
				const ufbx_mesh_part *part = &mesh->material_parts.data[p];
				for (size_t fi = 0; fi < part->face_indices.count; fi++) {
					uint32_t fx = part->face_indices.data[fi];
					if (fx < mesh->faces.count) face_mat[fx] = (uint32_t)p;
				}
			}
		}

		size_t tri_cap = (mesh->max_face_triangles > 0 ? mesh->max_face_triangles : 3) * 3;
		uint32_t *tri_tmp = (uint32_t *)malloc(tri_cap * sizeof(uint32_t));
		if (tri_tmp == NULL) {
			free(face_mat);
			write_err(err, err_cap, "内存不足");
			serpent_fbx_free(out);
			return 0;
		}

		for (size_t f = 0; f < mesh->faces.count; f++) {
			ufbx_face face = mesh->faces.data[f];
			if (face.num_indices < 3) continue;
			ufbx_panic panic;
			memset(&panic, 0, sizeof(panic));
			uint32_t num_tris = ufbx_catch_triangulate_face(&panic, tri_tmp, tri_cap, mesh, face);
			/* 不能仅靠 catch：它的检查通过之后，上游实现仍可能返回更多结果。 */
			if (panic.did_panic || num_tris > face.num_indices - 2 ||
			    num_tris > triangle_count - tbase) {
				if (err != NULL && err_cap > 0) {
					snprintf(err, err_cap, "FBX 三角化失败：%s",
						panic.did_panic ? panic.message : "输出数量超出分配范围");
				}
				free(tri_tmp);
				free(face_mat);
				serpent_fbx_free(out);
				return 0;
			}
			uint32_t mat = UINT32_MAX;
			if (face_mat != NULL && face_mat[f] != UINT32_MAX &&
			    face_mat[f] < mesh->materials.count) {
				int32_t scene_mat = material_scene_index(scene, mesh->materials.data[face_mat[f]]);
				if (scene_mat >= 0) mat = (uint32_t)scene_mat;
			}
			for (uint32_t k = 0; k < num_tris; k++) {
				for (size_t j = 0; j < 3; j++) {
					if (tri_tmp[k * 3 + j] < face.index_begin || tri_tmp[k * 3 + j] >= corners) {
						write_err(err, err_cap, "FBX 三角化返回了无效顶点索引");
						free(tri_tmp);
						free(face_mat);
						serpent_fbx_free(out);
						return 0;
					}
					out->triangles[tbase * 3 + j] = tri_tmp[k * 3 + j] + (uint32_t)vbase;
				}
				out->tri_material[tbase] = mat;
				tbase++;
			}
		}
		free(tri_tmp);
		free(face_mat);
		vbase += corners;
	}

	/* ---- 材质 ---- */
	if (scene->materials.count > UINT32_MAX || scene->textures.count > UINT32_MAX) {
		write_err(err, err_cap, "FBX 材质或贴图数量超出支持范围");
		serpent_fbx_free(out);
		return 0;
	}
	out->material_count = (uint32_t)scene->materials.count;
	if (out->material_count > 0) {
		out->materials =
			(serpent_fbx_material *)calloc(out->material_count, sizeof(serpent_fbx_material));
		if (out->materials == NULL) {
			write_err(err, err_cap, "内存不足");
			serpent_fbx_free(out);
			return 0;
		}
		for (size_t i = 0; i < scene->materials.count; i++) {
			const ufbx_material *m = scene->materials.data[i];
			const ufbx_material_map *base = &m->pbr.base_color;
			if (!base->has_value) {
				const ufbx_material_map *diffuse = &m->fbx.diffuse_color;
				if (diffuse->has_value) base = diffuse;
			}
			float r = 1.0f, g = 1.0f, b = 1.0f, a = 1.0f;
			if (base->has_value) {
				r = (float)base->value_vec4.x;
				g = (float)base->value_vec4.y;
				b = (float)base->value_vec4.z;
				a = (float)base->value_vec4.w;
			}
			out->materials[i].base_color[0] = r;
			out->materials[i].base_color[1] = g;
			out->materials[i].base_color[2] = b;
			out->materials[i].base_color[3] = a;
			out->materials[i].metallic =
				m->pbr.metalness.has_value ? (float)m->pbr.metalness.value_real : 0.0f;
			out->materials[i].roughness =
				m->pbr.roughness.has_value ? (float)m->pbr.roughness.value_real : 0.6f;
			out->materials[i].base_color_texture = texture_scene_index(scene, base->texture);
			out->materials[i].name = (m->name.data != NULL) ? m->name.data : "";
		}
	}

	/* ---- 贴图 ---- */
	out->texture_count = (uint32_t)scene->textures.count;
	if (out->texture_count > 0) {
		out->textures =
			(serpent_fbx_texture *)calloc(out->texture_count, sizeof(serpent_fbx_texture));
		if (out->textures == NULL) {
			write_err(err, err_cap, "内存不足");
			serpent_fbx_free(out);
			return 0;
		}
		for (size_t i = 0; i < scene->textures.count; i++) {
			const ufbx_texture *t = scene->textures.data[i];
			if (t->content.data != NULL && t->content.size > 0) {
				out->textures[i].data = (const uint8_t *)t->content.data;
				out->textures[i].size = t->content.size;
			}
			out->textures[i].relative_filename =
				(t->relative_filename.data != NULL) ? t->relative_filename.data : "";
		}
	}

	return 1;
}
