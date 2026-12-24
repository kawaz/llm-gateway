---
title: 成果物の attestation を actions/attest と build.yml の構成に揃える
status: open
category: request
created: 2026-12-24
origin: kawaz/bump-semver のセッションから
---

# 成果物の attestation を actions/attest と build.yml の構成に揃える

kawaz のリポで GitHub Release に添付する成果物に、同じ形で attestation を付けることになった (2026-12-24 に kawaz が、bump-semver で動いたら reference を更新して他のリポへ順次広げるのが良い、とコメント)。bump-semver v0.49.1 で動くことを確かめ、決まりと手順を claude-rules-personal の reference `justfile/release-pipeline` の「成果物の attestation」に書いた。

採否と直し方は、このリポの担当が裏取りしてから決めてほしい。

## 今の形との違い (2026-12-24 に release.yml を読んだ範囲)

- 今は `release.yml` の中で `actions/attest-build-provenance@v2` を使っている。この Action は v4 から `actions/attest` を呼ぶだけの wrapper になったので、`actions/attest@v4` を直接使う
- 公開状態を `gh api` で調べる step は、attestation の step に `if: ${{ !github.event.repository.private }}` を付ければ要らなくなる
- ビルド・署名・notarize・attestation を reusable workflow の `build.yml` に分け、`release.yml` は公開だけにする。同じ権限で書き換えられるので守れるのは SLSA Build Level 2 までで、分離は形式としての意味しか無い。そのことを `build.yml` のコメントに書く

## 気をつける点

- reusable workflow には secrets が自動では渡らない。署名の secrets は、呼び出し側の `secrets:` で名前を挙げて渡す
- attestation は、署名・notarize・圧縮が終わった後のファイルに付ける (今の形はそうなっている)

## 確認

`build.yml` は version を上げた push でしか動かない。入れるのは今でもよいが、次のリリースの時に reference にある検証スクリプトで全部の成果物を確かめる。

展開の一覧は bump-semver の `docs/issue/2026-12-24-roll-out-attestation-to-other-repos.md` にある。
