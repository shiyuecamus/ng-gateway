<?xml version="1.0" encoding="UTF-8"?>
<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4">
  <Header id="ng-engineering-laboratory" nameStructure="IEDName"/>
  <Communication>
    <SubNetwork name="Station" type="8-MMS">
      <ConnectedAP iedName="IED1" apName="Main">
        <Address><P type="IP">192.0.2.10</P></Address>
        <GSE ldInst="LD0" cbName="events">
          <Address>
            <P type="MAC-Address">01-0C-CD-01-00-01</P>
            <P type="APPID">0001</P>
            <P type="VLAN-ID">000</P>
            <P type="VLAN-PRIORITY">4</P>
          </Address>
          <MinTime unit="s" multiplier="m">4.125</MinTime>
          <MaxTime unit="s" multiplier="m">1000</MaxTime>
        </GSE>
      </ConnectedAP>
    </SubNetwork>
  </Communication>
  <IED name="IED1" manufacturer="ng-laboratory" configVersion="boot">
    <AccessPoint name="Main">
      <Server>
        <Authentication/>
        <LDevice inst="LD0" ldName="PlantDomain">
          <LN0 lnClass="LLN0" inst="" lnType="ZeroType">
            <DataSet name="Events">
              <FCDA ldInst="LD0" prefix="" lnClass="GGIO" lnInst="1" doName="Ind" daName="q" fc="ST"/>
              <FCDA ldInst="LD0" prefix="" lnClass="GGIO" lnInst="1" doName="Ind" daName="stVal" fc="ST"/>
              <FCDA ldInst="LD0" prefix="" lnClass="GGIO" lnInst="1" doName="Ind" daName="stVal" fc="ST"/>
              <FCDA ldInst="LD0" prefix="" lnClass="GGIO" lnInst="1" doName="Vector" daName="mag(1).f" fc="MX" ix="1"/>
              <FCDA ldInst="LD0" prefix="" lnClass="GGIO" lnInst="1" doName="Ind" fc="ST"/>
            </DataSet>
            <ReportControl name="urEvents" datSet="Events" rptID="DeclaredEvents" confRev="7" bufTime="20" intgPd="1000">
              <TrgOps dchg="true" qchg="true"/>
              <OptFields seqNum="true" timeStamp="true" reasonCode="true" dataSet="true" dataRef="true" configRef="true"/>
              <RptEnabled max="2"/>
            </ReportControl>
            <GSEControl name="events" datSet="Events" appID="StationEvents" confRev="7"/>
          </LN0>
          <LN lnClass="GGIO" inst="1" lnType="GioType">
            <DOI name="Ind"><DAI name="stVal"><Val>true</Val></DAI></DOI>
            <DOI name="Vector"><DAI name="numOfHar"><Val>3</Val></DAI><SDI name="mag" ix="0"><DAI name="f"><Val>2.5</Val></DAI></SDI></DOI>
          </LN>
        </LDevice>
      </Server>
    </AccessPoint>
    <AccessPoint name="Monitor"><ServerAt apName="Main"/></AccessPoint>
  </IED>
  <DataTypeTemplates>
    <LNodeType id="ZeroType" lnClass="LLN0"><DO name="Mod" type="ModeType"/></LNodeType>
    <LNodeType id="GioType" lnClass="GGIO"><DO name="Ind" type="SpsType"/><DO name="Vector" type="VectorType"/></LNodeType>
    <DOType id="ModeType" cdc="ENC"><DA name="stVal" fc="ST" bType="Enum" type="ModeValues"><Val>on</Val></DA></DOType>
    <DOType id="SpsType" cdc="SPS">
      <DA name="stVal" fc="ST" bType="BOOLEAN" dchg="true"><Val>false</Val></DA>
      <DA name="q" fc="ST" bType="Quality" qchg="true"/>
      <DA name="t" fc="ST" bType="Timestamp"/>
    </DOType>
    <DOType id="VectorType" cdc="MV"><DA name="numOfHar" bType="INT32" fc="CF" valKind="RO"><Val>2</Val></DA><DA name="mag" fc="MX" bType="Struct" type="AnalogueValue" count="numOfHar" dchg="true"/></DOType>
    <DAType id="AnalogueValue"><BDA name="f" bType="FLOAT32"><Val>1.25</Val></BDA></DAType>
    <EnumType id="ModeValues"><EnumVal ord="1">on</EnumVal><EnumVal ord="2">blocked</EnumVal></EnumType>
  </DataTypeTemplates>
</SCL>
