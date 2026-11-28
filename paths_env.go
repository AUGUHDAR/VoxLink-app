package main

// paths_env.go — 宿主环境注入的路径覆盖（安卓壳经 ProcessBuilder.environment() 传入）。
//
//	VOXLINK_HOME      设置/日志/工单/ModSync 配置的根目录（缺省沿用 os.UserConfigDir 桌面逻辑）
//	VOXLINK_EXT_ROOT  公共存储根（如 /storage/emulated/0），目录浏览器与启动器候选目录的边界
//
// 桌面/CLI 构建不设这两个变量时行为与 1.0.2 完全一致。

import (
	"os"
	"path/filepath"
	"strings"
)

// voxlinkHomeOverride 宿主指定的家目录；未设置或为空返回空串。
func voxlinkHomeOverride() string {
	return strings.TrimSpace(os.Getenv("VOXLINK_HOME"))
}

// voxlinkExtRoot 公共存储根；未设置返回空串。安卓上由壳传真实值，
// 其余平台恒空（目录浏览器与启动器候选都按"无公共存储"处理）。
func voxlinkExtRoot() string {
	return strings.TrimSpace(os.Getenv("VOXLINK_EXT_ROOT"))
}

// voxlinkModsDirOverride 宿主显式指定的 mods 目录（安卓启动器最可靠的一条：
// 它自己的目录布局它最清楚）。优先级高于一切自动探测。
func voxlinkModsDirOverride() string {
	return strings.TrimSpace(os.Getenv("VOXLINK_MODS_DIR"))
}

// voxlinkHomeDir 生效的家目录：注入值优先，否则落回桌面惯例。
// 设置文件、logs、tickets.json、modsync.json 全部以此为锚。
func voxlinkHomeDir() string {
	if h := voxlinkHomeOverride(); h != "" {
		return h
	}
	if dir, err := os.UserConfigDir(); err == nil && dir != "" {
		return filepath.Join(dir, "VoxLinkApp")
	}
	if home, err := os.UserHomeDir(); err == nil && home != "" {
		return filepath.Join(home, "VoxLinkApp")
	}
	return "."
}
