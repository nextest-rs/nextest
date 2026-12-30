# The nextest site

The nextest site ([nexte.st](https://nexte.st/)) is generated using [Zensical](https://zensical.org/).

For building and serving the site, [`uv`](https://docs.astral.sh/uv/) is
recommended. After installing it, run:

```
uv run zensical serve
```

The charts on the [download statistics page](https://nexte.st/docs/downloads/) aren't checked in. To
see them locally, run this from the root of the repository first:

```
./scripts/fetch-download-charts.sh
```
