# hibo npm 发布说明

三个包发布到公司 Nexus npm hosted 仓库，顺序必须是平台包在前、主包在后：

1. `hibo-win32-x64`
2. `hibo-linux-x64`
3. `hibo`

发布前在仓库根目录准备产物：

```sh
npm --prefix sdk/typescript install
npm --prefix sdk/typescript run build

cargo build --release -p agent-api --bin hibo

cp target/release/hibo.exe sdk/npm/hibo-win32-x64/bin/hibo.exe

# Linux 二进制在 Linux 环境构建（当前产物在 Ubuntu 22.04 上构建，glibc 2.35）
# cargo build --release -p agent-api --bin hibo
# cp target/release/hibo sdk/npm/hibo-linux-x64/bin/hibo
# chmod 755 sdk/npm/hibo-linux-x64/bin/hibo

npm pack --prefix sdk/typescript
npm pack --prefix sdk/npm/hibo-win32-x64
npm pack --prefix sdk/npm/hibo-linux-x64

# 在 Windows 上打包 Linux 包会丢失可执行位，需要修正
python sdk/npm/fix_tarball_mode.py sdk/npm/hibo-linux-x64/hibo-linux-x64-0.3.0.tgz
```

登录并发布：

```sh
npm publish --registry=https://nexus.bjgongruan.com/repository/npm-hosted/ --access public sdk/npm/hibo-win32-x64/hibo-win32-x64-0.3.0.tgz
npm publish --registry=https://nexus.bjgongruan.com/repository/npm-hosted/ --access public sdk/npm/hibo-linux-x64/hibo-linux-x64-0.3.0.tgz
npm publish --registry=https://nexus.bjgongruan.com/repository/npm-hosted/ --access public sdk/typescript/hibo-0.3.0.tgz
```

使用方在项目 `.npmrc` 中配置：

```ini
registry=https://nexus.bjgongruan.com/repository/npm-hosted/
```

本地验证安装与启动：

```sh
python test/e2e/npm_install_test.py
```
