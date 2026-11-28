//go:build cli

package main

// 13 份语言包 embed 进 CLI 构建：serve-ui 的移动 UI 全靠文案表渲染（安卓 APK 里
// 没有磁盘 lang/ 目录可找）。代价约 260KB，换三端一套 i18n。

import (
	"embed"
	"strings"
)

//go:embed lang/*.json
var embeddedLangFSCLI embed.FS

func init() {
	entries, err := embeddedLangFSCLI.ReadDir("lang")
	if err != nil {
		return
	}
	for _, e := range entries {
		if e.IsDir() {
			continue
		}
		raw, err := embeddedLangFSCLI.ReadFile("lang/" + e.Name())
		if err != nil {
			continue
		}
		registerLangPack(strings.TrimSuffix(e.Name(), ".json"), raw)
	}
	langsEmbedded = true
}
