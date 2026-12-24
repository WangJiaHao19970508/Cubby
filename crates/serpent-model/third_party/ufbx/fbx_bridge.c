/* 见 fbx_bridge.h 顶部说明。 */

#include "fbx_bridge.h"

#include <math.h>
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
	free(out->nodes);
	free(out->joints);
	free(out->skin_joints);
	free(out->skin_weights);
	if (out->clips != NULL) {
		for (uint32_t i = 0; i < out->clip_count; i++) {
			free(out->clips[i].samples);
		}
		free(out->clips);
	}
	if (out->owned_scene != NULL) {
		ufbx_free_scene((ufbx_scene *)out->owned_scene);
	}
	memset(out, 0, sizeof(*out));
}

/* ufbx 矩阵（basis cols[0..2] + 平移 cols[3]）→ 列主序 4×4（col*4+row）。 */
static void matrix_to_column_major(const ufbx_matrix *m, float out[16])
{
	for (int c = 0; c < 3; c++) {
		out[c * 4 + 0] = (float)m->cols[c].x;
		out[c * 4 + 1] = (float)m->cols[c].y;
		out[c * 4 + 2] = (float)m->cols[c].z;
		out[c * 4 + 3] = 0.0f;
	}
	out[12] = (float)m->cols[3].x;
	out[13] = (float)m->cols[3].y;
	out[14] = (float)m->cols[3].z;
	out[15] = 1.0f;
}

/* 片段里是否有任何节点属性被驱动（过滤掉 "Take 001" 这种空 take）。 */
static bool stack_animates_nodes(const ufbx_anim_stack *stack)
{
	if (stack->anim == NULL || stack->layers.count == 0) return false;
	for (size_t l = 0; l < stack->layers.count; l++) {
		const ufbx_anim_layer *layer = stack->layers.data[l];
		for (size_t p = 0; p < layer->anim_props.count; p++) {
			const ufbx_anim_prop *prop = &layer->anim_props.data[p];
			if (prop->element != NULL && prop->element->type == UFBX_ELEMENT_NODE) {
				return true;
			}
		}
	}
	return false;
}

/* 从曲线的关键帧间隔推断片段帧率；没有曲线时退回 30fps。 */
static double detect_stack_fps(const ufbx_anim_stack *stack)
{
	double candidate = 0.0;
	for (size_t l = 0; l < stack->layers.count; l++) {
		const ufbx_anim_layer *layer = stack->layers.data[l];
		for (size_t v = 0; v < layer->anim_values.count; v++) {
			const ufbx_anim_value *value = layer->anim_values.data[v];
			for (int c = 0; c < 3; c++) {
				const ufbx_anim_curve *curve = value->curves[c];
				if (curve == NULL || curve->keyframes.count < 2) continue;
				double delta = curve->keyframes.data[1].time - curve->keyframes.data[0].time;
				if (!(delta > 1e-5)) continue;
				double fps = 1.0 / delta;
				if (!(fps >= 1.0 && fps <= 240.0)) continue;
				double rounded = floor(fps + 0.5);
				if (fabs(fps - rounded) < 0.05) return rounded;
				if (candidate == 0.0) candidate = fps;
			}
		}
	}
	return candidate > 0.0 ? candidate : 30.0;
}

/* 两帧局部 TRS 的最大差异（四元数先对齐 q / -q）。 */
static float transform_sample_diff(const float *a, const float *b)
{
	float max_diff = 0.0f;
	for (int k = 0; k < 3; k++) {
		float d = fabsf(a[k] - b[k]);
		if (d > max_diff) max_diff = d;
	}
	float dot = a[3] * b[3] + a[4] * b[4] + a[5] * b[5] + a[6] * b[6];
	float sign = dot < 0.0f ? -1.0f : 1.0f;
	for (int k = 3; k < 7; k++) {
		float d = fabsf(a[k] - sign * b[k]);
		if (d > max_diff) max_diff = d;
	}
	for (int k = 7; k < 10; k++) {
		float d = fabsf(a[k] - b[k]);
		if (d > max_diff) max_diff = d;
	}
	return max_diff;
}

/*
 * 从 ufbx_scene 提取骨架节点、蒙皮与动画片段。
 *
 * - 节点只保留骨骼（LimbNode / 蒙皮簇引用的节点）及其祖先，并剔除隐式根节点；
 *   没有任何骨架的模型若带节点动画，则保留全部非根节点。
 * - 蒙皮合并成一套 Skin：每个簇一条 joint，绑定矩阵用
 *   geometry_to_bone * inverse(mesh_node.geometry_to_world)（顶点已烘焙到世界空间）。
 * - 动画按推断帧率对每个节点采样局部 TRS，导出到最后帧；
 *   过滤空 take，也过滤全程没有任何变化的片段。
 */
static int build_rig(const ufbx_scene *scene, uint32_t vertex_count, serpent_fbx_result *out,
                     char *err, size_t err_cap)
{
	const size_t total_nodes = scene->nodes.count;
	if (total_nodes == 0) return 1;
	if (total_nodes > UINT32_MAX) {
		write_err(err, err_cap, "FBX 节点数量超出支持范围");
		return 0;
	}
	int ok = 0;
	uint8_t *include = (uint8_t *)calloc(total_nodes, 1);
	uint32_t *order = (uint32_t *)malloc(total_nodes * sizeof(uint32_t));
	int32_t *new_index = (int32_t *)malloc(total_nodes * sizeof(int32_t));
	if (include == NULL || order == NULL || new_index == NULL) {
		write_err(err, err_cap, "内存不足");
		goto cleanup;
	}
	for (size_t i = 0; i < total_nodes; i++) new_index[i] = -1;

	bool any_seed = false;
	/* 蒙皮簇引用的骨骼节点 */
	for (size_t i = 0; i < total_nodes; i++) {
		const ufbx_node *node = scene->nodes.data[i];
		const ufbx_mesh *mesh = node->mesh;
		if (mesh == NULL || mesh->skin_deformers.count == 0) continue;
		const ufbx_skin_deformer *sd = mesh->skin_deformers.data[0];
		for (size_t c = 0; c < sd->clusters.count; c++) {
			const ufbx_node *bone = sd->clusters.data[c]->bone_node;
			if (bone == NULL || bone->is_root) continue;
			uint32_t bi = bone->element.typed_id;
			if (bi < total_nodes) {
				include[bi] = 1;
				any_seed = true;
			}
		}
	}
	/* LimbNode 骨骼本身 */
	for (size_t i = 0; i < total_nodes; i++) {
		const ufbx_node *node = scene->nodes.data[i];
		if (node->is_root) continue;
		if (node->bone != NULL) {
			include[i] = 1;
			any_seed = true;
		}
	}
	/* 骨骼的祖先节点（如 Armature 空物体）也保留，用于还原层级 */
	for (size_t i = 0; i < total_nodes; i++) {
		if (!include[i]) continue;
		const ufbx_node *parent = scene->nodes.data[i]->parent;
		while (parent != NULL && !parent->is_root) {
			uint32_t pi = parent->element.typed_id;
			if (pi >= total_nodes || include[pi]) break;
			include[pi] = 1;
			parent = parent->parent;
		}
	}
	const bool has_bones = scene->bones.count > 0 || any_seed;
	if (!any_seed) {
		/* 没有骨架：若是节点动画模型，需要把所有非根节点都纳入 */
		for (size_t i = 0; i < total_nodes; i++) {
			if (!scene->nodes.data[i]->is_root) include[i] = 1;
		}
	}

	/* 按 node_depth 分层排序，保证父节点一定排在子节点前面 */
	size_t max_depth = 0;
	for (size_t i = 0; i < total_nodes; i++) {
		if (!include[i]) continue;
		if (scene->nodes.data[i]->node_depth > max_depth) max_depth = scene->nodes.data[i]->node_depth;
	}
	uint32_t included_count = 0;
	for (size_t depth = 0; depth <= max_depth; depth++) {
		for (size_t i = 0; i < total_nodes; i++) {
			if (!include[i]) continue;
			if (scene->nodes.data[i]->node_depth != depth) continue;
			order[included_count] = (uint32_t)i;
			new_index[i] = (int32_t)included_count;
			included_count++;
		}
	}

	if (included_count > 0) {
		out->nodes = (serpent_fbx_node *)calloc(included_count, sizeof(serpent_fbx_node));
		if (out->nodes == NULL) {
			write_err(err, err_cap, "内存不足");
			goto cleanup;
		}
		out->node_count = included_count;
		for (uint32_t ni = 0; ni < included_count; ni++) {
			const ufbx_node *node = scene->nodes.data[order[ni]];
			serpent_fbx_node *dst = &out->nodes[ni];
			dst->name = node->name.data != NULL ? node->name.data : "";
			uint32_t parent = UINT32_MAX;
			const ufbx_node *p = node->parent;
			if (p != NULL && !p->is_root) {
				uint32_t pi = p->element.typed_id;
				if (pi < total_nodes && new_index[pi] >= 0) parent = (uint32_t)new_index[pi];
			}
			dst->parent = parent;
			ufbx_transform t = node->local_transform;
			dst->translation[0] = (float)t.translation.x;
			dst->translation[1] = (float)t.translation.y;
			dst->translation[2] = (float)t.translation.z;
			dst->rotation[0] = (float)t.rotation.x;
			dst->rotation[1] = (float)t.rotation.y;
			dst->rotation[2] = (float)t.rotation.z;
			dst->rotation[3] = (float)t.rotation.w;
			dst->scale[0] = (float)t.scale.x;
			dst->scale[1] = (float)t.scale.y;
			dst->scale[2] = (float)t.scale.z;
		}
	}

	/* ---- 蒙皮：合并所有网格的首个 skin deformer ---- */
	size_t total_clusters = 0;
	for (size_t i = 0; i < total_nodes; i++) {
		const ufbx_node *node = scene->nodes.data[i];
		if (node->mesh == NULL || node->mesh->skin_deformers.count == 0) continue;
		total_clusters += node->mesh->skin_deformers.data[0]->clusters.count;
	}
	if (total_clusters > 0 && vertex_count > 0 && included_count > 0) {
		if (total_clusters > UINT32_MAX || (size_t)vertex_count > SIZE_MAX / 16) {
			write_err(err, err_cap, "FBX 蒙皮数据超出支持范围");
			goto cleanup;
		}
		out->joints = (serpent_fbx_joint *)calloc(total_clusters, sizeof(serpent_fbx_joint));
		out->skin_joints = (uint32_t *)malloc((size_t)vertex_count * 4 * sizeof(uint32_t));
		out->skin_weights = (float *)calloc((size_t)vertex_count * 4, sizeof(float));
		if (out->joints == NULL || out->skin_joints == NULL || out->skin_weights == NULL) {
			write_err(err, err_cap, "内存不足");
			goto cleanup;
		}
		for (size_t k = 0; k < (size_t)vertex_count * 4; k++) out->skin_joints[k] = UINT32_MAX;

		size_t vbase = 0;
		uint32_t joint_write = 0;
		for (size_t i = 0; i < total_nodes; i++) {
			const ufbx_node *node = scene->nodes.data[i];
			const ufbx_mesh *mesh = node->mesh;
			if (mesh == NULL || mesh->num_indices == 0) continue;
			const size_t corners = mesh->num_indices;
			if (mesh->skin_deformers.count > 0) {
				const ufbx_skin_deformer *sd = mesh->skin_deformers.data[0];
				const size_t cluster_count = sd->clusters.count;
				uint32_t *cluster_joint = (uint32_t *)malloc((cluster_count + 1) * sizeof(uint32_t));
				if (cluster_joint == NULL) {
					write_err(err, err_cap, "内存不足");
					goto cleanup;
				}
				for (size_t c = 0; c < cluster_count; c++) cluster_joint[c] = UINT32_MAX;
				ufbx_matrix inv_wbind = ufbx_matrix_invert(&node->geometry_to_world);
				for (size_t c = 0; c < cluster_count; c++) {
					const ufbx_skin_cluster *cl = sd->clusters.data[c];
					if (cl->bone_node == NULL) continue;
					uint32_t bi = cl->bone_node->element.typed_id;
					if (bi >= total_nodes || new_index[bi] < 0) continue;
					ufbx_matrix inv_bind = ufbx_matrix_mul(&cl->geometry_to_bone, &inv_wbind);
					serpent_fbx_joint *joint = &out->joints[joint_write];
					joint->node = (uint32_t)new_index[bi];
					matrix_to_column_major(&inv_bind, joint->inverse_bind);
					cluster_joint[c] = joint_write;
					joint_write++;
				}
				out->joint_count = joint_write;
				for (size_t c = 0; c < corners; c++) {
					uint32_t vi = c < mesh->vertex_indices.count ? mesh->vertex_indices.data[c] : (uint32_t)c;
					if (vi >= sd->vertices.count) continue;
					ufbx_skin_vertex sv = sd->vertices.data[vi];
					float best_w[4] = {0.0f, 0.0f, 0.0f, 0.0f};
					uint32_t best_j[4] = {UINT32_MAX, UINT32_MAX, UINT32_MAX, UINT32_MAX};
					double total = 0.0;
					for (uint32_t k = 0; k < sv.num_weights; k++) {
						uint32_t wi = sv.weight_begin + k;
						if (wi >= sd->weights.count) break;
						ufbx_skin_weight sw = sd->weights.data[wi];
						if (sw.cluster_index >= cluster_count) continue;
						uint32_t jidx = cluster_joint[sw.cluster_index];
						if (jidx == UINT32_MAX || !(sw.weight > 0.0)) continue;
						total += sw.weight;
						int slot = 4;
						for (int s = 0; s < 4; s++) {
							if (sw.weight > (double)best_w[s]) { slot = s; break; }
						}
						if (slot < 4) {
							for (int s = 3; s > slot; s--) {
								best_w[s] = best_w[s - 1];
								best_j[s] = best_j[s - 1];
							}
							best_w[slot] = (float)sw.weight;
							best_j[slot] = jidx;
						}
					}
					if (total > 1e-8) {
						size_t o = (vbase + c) * 4;
						for (int s = 0; s < 4; s++) {
							if (best_j[s] != UINT32_MAX && best_w[s] > 0.0f) {
								out->skin_joints[o + s] = best_j[s];
								out->skin_weights[o + s] = (float)((double)best_w[s] / total);
							}
						}
					}
				}
				free(cluster_joint);
			}
			vbase += corners;
		}
	}

	/* ---- 动画：按原帧率采样节点局部 TRS ---- */
	const size_t MAX_BAKED_FRAMES = 4096;
	const size_t MAX_SAMPLE_FLOATS = (size_t)32 * 1024 * 1024;
	serpent_fbx_clip *clips = NULL;
	uint32_t clip_count = 0, clip_cap = 0;
	for (size_t s = 0; s < scene->anim_stacks.count && included_count > 0; s++) {
		const ufbx_anim_stack *stack = scene->anim_stacks.data[s];
		if (!stack_animates_nodes(stack)) continue;
		double duration = stack->time_end - stack->time_begin;
		if (!(duration > 1e-4) || !isfinite(duration)) continue;
		double fps = detect_stack_fps(stack);
		if (!(fps > 0.5)) fps = 30.0;
		size_t frame_count = (size_t)(duration * fps + 0.5) + 1;
		if (frame_count < 2) frame_count = 2;
		size_t max_by_mem = MAX_SAMPLE_FLOATS / ((size_t)included_count * 10);
		if (max_by_mem < 2) max_by_mem = 2;
		if (frame_count > MAX_BAKED_FRAMES) frame_count = MAX_BAKED_FRAMES;
		if (frame_count > max_by_mem) frame_count = max_by_mem;
		if (frame_count < 2) continue;
		size_t sample_total = frame_count * (size_t)included_count * 10;
		if (sample_total > SIZE_MAX / sizeof(float)) {
			write_err(err, err_cap, "FBX 动画数据过大");
			goto cleanup;
		}
		float *samples = (float *)malloc(sample_total * sizeof(float));
		if (samples == NULL) {
			write_err(err, err_cap, "内存不足");
			goto cleanup;
		}
		bool varies = false;
		for (size_t f = 0; f < frame_count; f++) {
			double time = stack->time_begin + duration * ((double)f / (double)(frame_count - 1));
			for (uint32_t ni = 0; ni < included_count; ni++) {
				const ufbx_node *node = scene->nodes.data[order[ni]];
				ufbx_transform t = ufbx_evaluate_transform(stack->anim, node, time);
				float *dst = samples + ((size_t)f * included_count + ni) * 10;
				dst[0] = (float)t.translation.x;
				dst[1] = (float)t.translation.y;
				dst[2] = (float)t.translation.z;
				dst[3] = (float)t.rotation.x;
				dst[4] = (float)t.rotation.y;
				dst[5] = (float)t.rotation.z;
				dst[6] = (float)t.rotation.w;
				dst[7] = (float)t.scale.x;
				dst[8] = (float)t.scale.y;
				dst[9] = (float)t.scale.z;
			}
			if (f > 0 && !varies) {
				for (uint32_t ni = 0; ni < included_count; ni++) {
					const float *first = samples + ni * 10;
					const float *current = samples + ((size_t)f * included_count + ni) * 10;
					if (transform_sample_diff(current, first) > 1e-5f) {
						varies = true;
						break;
					}
				}
			}
		}
		if (!varies) {
			free(samples);
			continue;
		}
		if (clip_count == clip_cap) {
			uint32_t new_cap = clip_cap == 0 ? 4 : clip_cap * 2;
			serpent_fbx_clip *grown = (serpent_fbx_clip *)realloc(clips, (size_t)new_cap * sizeof(serpent_fbx_clip));
			if (grown == NULL) {
				free(samples);
				write_err(err, err_cap, "内存不足");
				goto cleanup;
			}
			clips = grown;
			clip_cap = new_cap;
			out->clips = clips;
		}
		serpent_fbx_clip *clip = &clips[clip_count++];
		memset(clip, 0, sizeof(*clip));
		clip->name = (stack->name.data != NULL && stack->name.data[0] != '\0') ? stack->name.data : "Clip";
		clip->duration = (float)duration;
		clip->fps = (float)((double)(frame_count - 1) / duration);
		clip->frame_count = (uint32_t)frame_count;
		clip->samples = samples;
		/* 立即挂到 out 上，后续失败时 serpent_fbx_free 能一起释放 */
		out->clips = clips;
		out->clip_count = clip_count;
	}

	/* 既没有骨架/蒙皮，也没有任何有效动画片段：不挂 Armature */
	if (out->joint_count == 0 && out->clip_count == 0 && !has_bones) {
		free(out->nodes);
		out->nodes = NULL;
		out->node_count = 0;
		free(out->joints);
		out->joints = NULL;
		out->joint_count = 0;
		free(out->skin_joints);
		out->skin_joints = NULL;
		free(out->skin_weights);
		out->skin_weights = NULL;
	}
	ok = 1;

cleanup:
	free(include);
	free(order);
	free(new_index);
	return ok;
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
	/* 骨架和动画在 Rust 侧按骨架数据结构自行求值（骨骼辅助线、时间轴播放），
	 * 这里保留动画数据但不让 ufbx 把蒙皮烘焙进顶点，也不预求值缓存。 */
	opts.ignore_animation = false;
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

	/* ---- 骨架 / 蒙皮 / 动画 ---- */
	if (!build_rig(scene, (uint32_t)vertex_count, out, err, err_cap)) {
		serpent_fbx_free(out);
		return 0;
	}

	return 1;
}
