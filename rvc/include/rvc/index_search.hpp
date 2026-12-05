// 搬运自 Mozart-Old/rvc-backend/include/rvc/index_search.hpp，未改动。
#pragma once

#include <cstdint>
#include <vector>
#include <string>
#include <filesystem>

namespace rvc {

// 加载并检索 RVC 训练管线产出的 FAISS IndexIVFFlat（"IwFl"）索引文件。
// 序列化布局按 faiss 1.7.2～1.15 源码 + 真实 RVC .index 文件逐字节核对实现，
// 详见 index_search.cpp 顶部的布局注释。
class IndexSearch {
public:
    static constexpr uint32_t kNeighbours = 8;

    bool load(const std::filesystem::path& index_path, uint32_t feature_dim = 768);
    bool loaded() const { return !centroids_.empty(); }

    // RVC 的 .index 文件名写死 nprobe_1。文件里的值只作为默认值；
    // 提高 nprobe 会扩大候选表范围，减少候选不足 8 个而跳过的帧。
    void set_nprobe(uint32_t nprobe) { nprobe_ = nprobe == 0 ? 1 : nprobe; }
    uint32_t nprobe() const { return nprobe_; }
    uint32_t feature_dim() const { return feature_dim_; }
    uint64_t ntotal() const { return ntotal_; }
    uint64_t skipped_frames() const { return skipped_frames_; }

    struct SearchWithCentroidsResult {
        std::vector<float> blended;
        std::vector<float> nearest_centroids;
        size_t matched_frames = 0;
        size_t skipped_frames = 0;
    };

    std::vector<float> search(const std::vector<float>& features,
                              uint32_t feat_dim, float index_rate);
    SearchWithCentroidsResult search_with_centroids(
        const std::vector<float>& features, uint32_t feat_dim) const;

private:
    uint32_t feature_dim_ = 768;
    uint32_t nlist_ = 0;
    uint32_t nprobe_ = 1;
    uint64_t skipped_frames_ = 0;
    uint64_t ntotal_ = 0;
    // 扁平存储：质心 nlist_ × feature_dim_；全部倒排向量按表顺序拼接。
    std::vector<float> centroids_;
    std::vector<float> codes_;
    std::vector<uint64_t> list_offsets_;  // nlist_ + 1 个，指向 codes_ 的表起点

    bool parse_ivf_index(const std::filesystem::path& path);
    void find_nearest_centroids(const float* vec, std::vector<uint32_t>& ids) const;
    std::vector<float> search_impl(
        const std::vector<float>& features,
        uint32_t feat_dim,
        float index_rate,
        uint32_t nprobe_override,
        std::vector<float>* nearest_centroids_out,
        size_t* matched_frames_out,
        size_t* skipped_frames_out
    ) const;
};

} // namespace rvc
