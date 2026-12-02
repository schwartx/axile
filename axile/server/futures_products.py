"""面向合约资料搜索的品种名称；代码及归属沿用期货时段表。"""

from axile.executor.ctp_product_sessions import CTP_PRODUCT_SESSIONS

_NAMES = dict(
    item.split(":", 1)
    for item in (
        "ic:中证500 if:沪深300 ih:上证50 im:中证1000 t:10年期国债 tf:5年期国债 tl:30年期国债 ts:2年期国债 "
        "ap:苹果 cf:棉花 cj:红枣 cy:棉纱 fg:玻璃 jr:粳稻 lr:晚籼稻 ma:甲醇 oi:菜油 pf:短纤 pk:花生 "
        "pl:丙烯 pm:普麦 pr:瓶片 px:对二甲苯 ri:早籼稻 rm:菜粕 rs:菜籽 sa:纯碱 sf:硅铁 sh:烧碱 sm:锰硅 "
        "sr:白糖 ta:PTA ur:尿素 wh:强麦 zc:动力煤 "
        "a:豆一 b:豆二 bb:胶合板 bz:纯苯 c:玉米 cs:玉米淀粉 eb:苯乙烯 eg:乙二醇 fb:纤维板 i:铁矿石 "
        "j:焦炭 jd:鸡蛋 jm:焦煤 l:聚乙烯 lg:原木 lh:生猪 m:豆粕 p:棕榈油 pg:液化石油气 pp:聚丙烯 "
        "rr:粳米 v:PVC y:豆油 lc:碳酸锂 pd:钯 ps:多晶硅 pt:铂 si:工业硅 bc:国际铜 lu:低硫燃料油 "
        "nr:20号胶 sc:原油 ec:集运指数 ad:铸造铝合金 ag:白银 al:铝 ao:氧化铝 au:黄金 br:丁二烯橡胶 "
        "bu:沥青 cu:铜 fu:燃料油 hc:热卷 ni:镍 op:胶版印刷纸 pb:铅 rb:螺纹钢 ru:天然橡胶 "
        "sn:锡 sp:纸浆 ss:不锈钢 wr:线材 zn:锌"
    ).split()
)

PRODUCTS = {
    code.lower(): (exchange, code, _NAMES.get(code.lower(), code))
    for exchange, code in sorted(CTP_PRODUCT_SESSIONS)
    if code.isalpha()
}
